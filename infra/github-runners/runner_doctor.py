#!/usr/bin/env python3
"""Audit, drift checker, and safe disk-reclamation utility for Awaken self-hosted runners.

Pure Python 3.11+ stdlib (`tomllib`). Reads declarative expectations from manifest.toml.
"""

from __future__ import annotations

import argparse
import configparser
import dataclasses
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_MANIFEST = SCRIPT_DIR / "manifest.toml"

PROFILE_ALIASES = {
    "native-heavy": "linux-native-heavy",
    "wsl2": "linux-wsl2",
    "base": "linux-base",
}

CANONICAL_CAPABILITIES = (
    "cap-base",
    "cap-podman",
    "cap-cluster",
    "cap-formal",
    "cap-mac",
    "cap-win",
)

LINUX_BASE_FORBIDDEN_REQUIRED_TOOLS = frozenset(
    {"podman", "docker", "docker-buildx", "kani", "tla2tools", "tlapm", "k3d"}
)

CANONICAL_LABELS: dict[str, list[str]] = {
    "linux-native-heavy": [
        "self-hosted",
        "linux",
        "x64",
        "awaken-full-gate",
        "awaken-heavy",
        "cap-base",
        "cap-podman",
        "cap-cluster",
        "cap-formal",
    ],
    "linux-wsl2": [
        "self-hosted",
        "linux",
        "x64",
        "awaken-full-gate",
        "awaken-wsl2",
        "cap-base",
        "cap-podman",
        "cap-formal",
    ],
    "linux-base": [
        "self-hosted",
        "linux",
        "x64",
        "awaken-full-gate",
        "cap-base",
    ],
    "macos-arm64": ["self-hosted", "macos", "arm64", "awaken-mac", "cap-mac"],
    "windows-x64": ["self-hosted", "windows", "x64", "awaken-win", "cap-win"],
}


@dataclasses.dataclass(frozen=True)
class CheckResult:
    name: str
    status: str  # PASS | WARN | FAIL | SKIP
    detail: str
    remediation: str = ""

    def to_dict(self) -> dict[str, str]:
        data = {"name": self.name, "status": self.status, "detail": self.detail}
        if self.remediation:
            data["remediation"] = self.remediation
        return data


def resolve_profile_name(name: str) -> str:
    return PROFILE_ALIASES.get(name, name)


def load_manifest(path: Path = DEFAULT_MANIFEST) -> dict[str, Any]:
    return tomllib.loads(path.read_text(encoding="utf-8"))


def validate_manifest(manifest: dict[str, Any], base_dir: Path = SCRIPT_DIR) -> list[str]:
    errors: list[str] = []
    if manifest.get("schema_version") != 1:
        errors.append(f"schema_version must be 1, got {manifest.get('schema_version')!r}")

    fleet = manifest.get("fleet")
    if not isinstance(fleet, dict):
        errors.append("missing [fleet] table")
    else:
        for key in (
            "repository",
            "repository_url",
            "runner_group",
            "min_free_gb",
            "warn_free_gb",
            "stale_diag_retention_days",
        ):
            if key not in fleet:
                errors.append(f"[fleet] missing required key '{key}'")
        if fleet.get("repository") != "awakenworks/awaken":
            errors.append(f"[fleet].repository expected 'awakenworks/awaken', got {fleet.get('repository')!r}")
        if fleet.get("runner_group") != "local-runners":
            errors.append(f"[fleet].runner_group expected 'local-runners', got {fleet.get('runner_group')!r}")

    templates = manifest.get("templates")
    if not isinstance(templates, dict) or not templates:
        errors.append("missing or empty [templates] table")
    else:
        for key, rel_path in sorted(templates.items()):
            if not isinstance(rel_path, str) or not rel_path:
                errors.append(f"[templates].{key} must be a non-empty string path")
                continue
            full_path = base_dir / rel_path
            if not full_path.is_file():
                errors.append(f"[templates].{key} points to missing file: {rel_path}")

    capabilities = manifest.get("capabilities")
    if not isinstance(capabilities, dict):
        errors.append("missing [capabilities] table")
    else:
        for cap in CANONICAL_CAPABILITIES:
            if not isinstance(capabilities.get(cap), str) or not capabilities[cap].strip():
                errors.append(f"[capabilities] missing description for '{cap}'")

    profiles = manifest.get("profiles")
    if not isinstance(profiles, dict):
        errors.append("missing [profiles] table")
        return errors

    for expected_name, expected_labels in CANONICAL_LABELS.items():
        prof = profiles.get(expected_name)
        if not isinstance(prof, dict):
            errors.append(f"missing required profile '{expected_name}'")
            continue
        if prof.get("labels") != expected_labels:
            errors.append(
                f"profile '{expected_name}' labels mismatch: expected {expected_labels}, got {prof.get('labels')!r}"
            )
        for req_key in (
            "os",
            "arch",
            "default_runner_dir",
            "default_work_folder",
            "min_ram_gb",
            "min_free_disk_gb",
            "required_tools",
            "work_folder_policy",
            "cargo_config",
            "pip_config",
            "git_config",
            "runner_env",
        ):
            if req_key not in prof:
                errors.append(f"profile '{expected_name}' missing required key '{req_key}'")
        if expected_name == "linux-wsl2":
            wsl = prof.get("wsl2_specific")
            if not isinstance(wsl, dict):
                errors.append("profile 'linux-wsl2' missing [profiles.linux-wsl2.wsl2_specific]")
            else:
                for wkey in (
                    "tool_python_version",
                    "tool_python_arch",
                    "wslconfig_networking_mode",
                    "wslconfig_memory",
                    "wslconfig_swap",
                    "wslconfig_processors",
                    "windows_proxy_task_name",
                ):
                    if wkey not in wsl:
                        errors.append(f"profile 'linux-wsl2'.wsl2_specific missing '{wkey}'")
            wfp = prof.get("work_folder_policy", {})
            if not wfp.get("must_be_outside_home"):
                errors.append("profile 'linux-wsl2'.work_folder_policy.must_be_outside_home must be true")
        if expected_name == "linux-base":
            req_tools = set(prof.get("required_tools", []))
            forbidden = sorted(req_tools & LINUX_BASE_FORBIDDEN_REQUIRED_TOOLS)
            if forbidden:
                errors.append(
                    f"profile 'linux-base' must not require heavy/container tools: {', '.join(forbidden)}"
                )
    return errors


def validate_shell_scripts(base_dir: Path = SCRIPT_DIR) -> list[str]:
    errors: list[str] = []
    if shutil.which("bash") is None:
        return ["bash binary not found for shell syntax check"]
    for script in sorted(base_dir.glob("*.sh")):
        proc = subprocess.run(
            ["bash", "-n", str(script)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            errors.append(f"bash -n failed for {script.name}: {proc.stderr.strip()}")
    return errors


def _nearest_existing_dir(path: Path) -> Path:
    cur = path.resolve(strict=False)
    while not cur.exists() and cur != cur.parent:
        cur = cur.parent
    return cur


def check_disk_headroom(path: Path, min_free_gb: int, warn_free_gb: int) -> CheckResult:
    probe = _nearest_existing_dir(path)
    usage = shutil.disk_usage(probe)
    free_gb = usage.free / (1024**3)
    if free_gb < min_free_gb:
        return CheckResult(
            name="disk_headroom",
            status="FAIL",
            detail=f"{probe} has {free_gb:.1f} GiB free (< {min_free_gb} GiB minimum)",
            remediation="Run runner_doctor.py --reclaim or scripts/ci/reclaim_build_space.py --summary.",
        )
    if free_gb < warn_free_gb:
        return CheckResult(
            name="disk_headroom",
            status="WARN",
            detail=f"{probe} has {free_gb:.1f} GiB free (< {warn_free_gb} GiB warning threshold)",
            remediation="Schedule cleanup before heavy formal/E2E gates.",
        )
    return CheckResult(
        name="disk_headroom",
        status="PASS",
        detail=f"{probe} has {free_gb:.1f} GiB free (min {min_free_gb} GiB, warn {warn_free_gb} GiB)",
    )


def check_work_folder_policy(work_folder: Path, home_dir: Path, policy: dict[str, Any]) -> CheckResult:
    work = work_folder.resolve(strict=False)
    home = home_dir.resolve(strict=False)
    issues: list[str] = []

    if policy.get("must_be_outside_home") and (work == home or home in work.parents):
        issues.append(f"workFolder '{work}' is inside HOME '{home}'")

    if policy.get("forbid_ancestor_cargo_config", True):
        for ancestor in (work, *work.parents):
            for fname in ("config", "config.toml"):
                candidate = ancestor / ".cargo" / fname
                if candidate.exists():
                    issues.append(f"ancestor Cargo config detected at '{candidate}'")

    if issues:
        recommended = policy.get("recommended_path", "/srv/awaken-runner/_work")
        return CheckResult(
            name="work_folder_ancestor_cargo",
            status="FAIL",
            detail="; ".join(issues),
            remediation=f"Move runner workFolder to '{recommended}' outside $HOME with no ancestor .cargo/config.toml.",
        )
    return CheckResult(
        name="work_folder_ancestor_cargo",
        status="PASS",
        detail=f"workFolder '{work}' has no ancestor .cargo/config.toml and obeys home-isolation policy",
    )


def check_runner_json(runner_dir: Path, expected_work_folder: Path | None = None) -> CheckResult:
    runner_json = runner_dir / ".runner"
    if not runner_json.is_file():
        return CheckResult(
            name="runner_json_integrity",
            status="WARN",
            detail=f"{runner_json} not found (runner not registered yet)",
            remediation="Register the runner via provision script --register or ./config.sh.",
        )
    raw = runner_json.read_bytes()
    if b"\r" in raw:
        return CheckResult(
            name="runner_json_integrity",
            status="FAIL",
            detail=f"{runner_json} contains CR/CRLF bytes (\\r), which corrupts workFolder path parsing",
            remediation="Strip \\r bytes (or re-run provision-linux.sh) so .runner is LF-only UTF-8 JSON.",
        )
    try:
        data = json.loads(raw.decode("utf-8-sig"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        return CheckResult(
            name="runner_json_integrity",
            status="FAIL",
            detail=f"{runner_json} is not valid UTF-8 JSON: {exc}",
        )
    wf_raw = data.get("workFolder")
    if not isinstance(wf_raw, str) or not wf_raw or wf_raw != wf_raw.strip():
        return CheckResult(
            name="runner_json_integrity",
            status="FAIL",
            detail=f"{runner_json} has malformed workFolder value: {wf_raw!r}",
        )
    resolved_wf = Path(wf_raw) if Path(wf_raw).is_absolute() else (runner_dir / wf_raw)
    if expected_work_folder is not None and resolved_wf.resolve(strict=False) != expected_work_folder.resolve(strict=False):
        return CheckResult(
            name="runner_json_integrity",
            status="WARN",
            detail=f".runner workFolder resolves to '{resolved_wf}', differs from audited --work-folder '{expected_work_folder}'",
        )
    return CheckResult(
        name="runner_json_integrity",
        status="PASS",
        detail=f"{runner_json} is LF-only valid JSON (agentName={data.get('agentName')!r}, workFolder={wf_raw!r})",
    )


def check_cargo_config(cargo_config_path: Path, expected: dict[str, Any]) -> CheckResult:
    if not cargo_config_path.is_file():
        return CheckResult(
            name="cargo_config",
            status="FAIL",
            detail=f"missing Cargo config at {cargo_config_path}",
            remediation="Run the OS provision script to render ~/.cargo/config.toml.",
        )
    try:
        data = tomllib.loads(cargo_config_path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        return CheckResult(
            name="cargo_config",
            status="FAIL",
            detail=f"invalid TOML in {cargo_config_path}: {exc}",
        )

    drifts: list[str] = []
    net = data.get("net", {})
    http = data.get("http", {})
    build = data.get("build", {})

    exp_retry = expected.get("net_retry")
    if exp_retry is not None and net.get("retry") != exp_retry:
        drifts.append(f"net.retry={net.get('retry')!r} (expected {exp_retry})")

    exp_timeout = expected.get("http_timeout")
    if exp_timeout is not None and http.get("timeout") != exp_timeout:
        drifts.append(f"http.timeout={http.get('timeout')!r} (expected {exp_timeout})")

    if expected.get("net_git_fetch_with_cli") and net.get("git-fetch-with-cli") is not True:
        drifts.append(f"net.git-fetch-with-cli={net.get('git-fetch-with-cli')!r} (expected true)")

    if "incremental" in expected and build.get("incremental") is not expected["incremental"]:
        drifts.append(f"build.incremental={build.get('incremental')!r} (expected {expected['incremental']!r})")

    exp_wrapper = expected.get("rustc_wrapper")
    if exp_wrapper:
        actual_wrapper = str(build.get("rustc-wrapper", ""))
        if not actual_wrapper or Path(actual_wrapper).name != Path(exp_wrapper).name:
            drifts.append(f"build.rustc-wrapper={actual_wrapper!r} (expected *{exp_wrapper})")

    exp_jobs = expected.get("jobs")
    if exp_jobs is not None and build.get("jobs") != exp_jobs:
        drifts.append(f"build.jobs={build.get('jobs')!r} (expected {exp_jobs})")

    if drifts:
        return CheckResult(
            name="cargo_config",
            status="WARN",
            detail=f"{cargo_config_path} drift: " + "; ".join(drifts),
            remediation="Re-run the provision script to align ~/.cargo/config.toml with manifest.toml.",
        )
    return CheckResult(
        name="cargo_config",
        status="PASS",
        detail=f"{cargo_config_path} matches manifest Cargo hardening settings",
    )


def check_pip_config(pip_config_path: Path, expected: dict[str, Any]) -> CheckResult:
    if not pip_config_path.is_file():
        return CheckResult(
            name="pip_config",
            status="WARN",
            detail=f"missing pip config at {pip_config_path}",
            remediation="Run the provision script to write pip mirror/timeout/retries.",
        )
    parser = configparser.ConfigParser()
    try:
        parser.read(pip_config_path, encoding="utf-8")
    except configparser.Error as exc:
        return CheckResult(
            name="pip_config",
            status="FAIL",
            detail=f"invalid pip config {pip_config_path}: {exc}",
        )
    drifts: list[str] = []
    if not parser.has_section("global"):
        drifts.append("missing [global] section")
    else:
        idx = parser.get("global", "index-url", fallback="").strip()
        if not idx:
            drifts.append("missing global.index-url")
        timeout = parser.get("global", "timeout", fallback="").strip()
        if timeout != str(expected.get("timeout")):
            drifts.append(f"global.timeout={timeout!r} (expected {expected.get('timeout')!r})")
        retries = parser.get("global", "retries", fallback="").strip()
        if retries != str(expected.get("retries")):
            drifts.append(f"global.retries={retries!r} (expected {expected.get('retries')!r})")
    if drifts:
        return CheckResult(
            name="pip_config",
            status="WARN",
            detail=f"{pip_config_path} drift: " + "; ".join(drifts),
            remediation="Re-run the provision script to align pip.conf.",
        )
    return CheckResult(
        name="pip_config",
        status="PASS",
        detail=f"{pip_config_path} matches manifest pip settings",
    )


def _read_git_settings(git_config_path: Path | None) -> dict[str, str]:
    cmd = ["git", "config", "--list"]
    if git_config_path is not None:
        cmd = ["git", "config", "--file", str(git_config_path), "--list"]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    settings: dict[str, str] = {}
    if proc.returncode != 0:
        return settings
    for line in proc.stdout.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            settings[k.strip().lower()] = v.strip()
    return settings


def check_git_config(expected: dict[str, Any], git_config_path: Path | None = None) -> CheckResult:
    if git_config_path is not None and not git_config_path.is_file():
        return CheckResult(
            name="git_config",
            status="WARN",
            detail=f"git config file not found: {git_config_path}",
            remediation="Run the provision script to generate the runner git config.",
        )
    if shutil.which("git") is None:
        return CheckResult(name="git_config", status="FAIL", detail="git executable not found on PATH")

    settings = _read_git_settings(git_config_path)
    drifts: list[str] = []

    exp_ver = str(expected.get("http_version", "HTTP/1.1"))
    if settings.get("http.version") != exp_ver:
        drifts.append(f"http.version={settings.get('http.version')!r} (expected {exp_ver!r})")

    exp_buf = str(expected.get("http_post_buffer", 524288000))
    if settings.get("http.postbuffer") != exp_buf:
        drifts.append(f"http.postBuffer={settings.get('http.postbuffer')!r} (expected {exp_buf!r})")

    exp_low = str(expected.get("http_low_speed_time", 120))
    if settings.get("http.lowspeedtime") != exp_low:
        drifts.append(f"http.lowSpeedTime={settings.get('http.lowspeedtime')!r} (expected {exp_low!r})")

    if expected.get("core_longpaths") is True and settings.get("core.longpaths", "").lower() != "true":
        drifts.append(f"core.longpaths={settings.get('core.longpaths')!r} (expected 'true')")

    if "core_autocrlf" in expected:
        want = "true" if expected["core_autocrlf"] else "false"
        if settings.get("core.autocrlf", "").lower() != want:
            drifts.append(f"core.autocrlf={settings.get('core.autocrlf')!r} (expected {want!r})")

    if drifts:
        return CheckResult(
            name="git_config",
            status="WARN",
            detail="git config drift: " + "; ".join(drifts),
            remediation="Run the provision script to apply Git HTTP/1.1 and buffer hardening.",
        )
    source_desc = str(git_config_path) if git_config_path else "effective git config"
    return CheckResult(
        name="git_config",
        status="PASS",
        detail=f"{source_desc} matches manifest Git settings",
    )


def check_linux_user_linger() -> CheckResult:
    if shutil.which("loginctl") is None:
        return CheckResult(
            name="linux_user_linger",
            status="WARN",
            detail="loginctl not found; unable to verify systemd user linger for rootless podman",
        )
    user = os.environ.get("USER") or os.environ.get("LOGNAME") or ""
    if not user:
        return CheckResult(
            name="linux_user_linger",
            status="WARN",
            detail="USER env unset; unable to verify loginctl linger state",
        )
    proc = subprocess.run(
        ["loginctl", "show-user", user, "-p", "Linger", "--value"],
        capture_output=True,
        text=True,
        check=False,
    )
    value = proc.stdout.strip().lower()
    if proc.returncode == 0 and value == "yes":
        return CheckResult(
            name="linux_user_linger",
            status="PASS",
            detail=f"systemd user linger enabled for '{user}' (rootless podman D-Bus persistent)",
        )
    return CheckResult(
        name="linux_user_linger",
        status="WARN",
        detail=f"systemd user linger is '{value or 'unknown'}' for '{user}' (rootless podman in systemd services needs Linger=yes)",
        remediation=f"Run `sudo loginctl enable-linger {user}` so /run/user/$(id -u)/bus stays active.",
    )


def parse_macos_pmset_sleep(output: str) -> CheckResult:
    sleep_disabled = re.search(r"(?m)^\s*SleepDisabled\s+(\d+)\b", output)
    if sleep_disabled and sleep_disabled.group(1) == "1":
        return CheckResult(
            name="macos_sleep_prevention",
            status="PASS",
            detail="macOS system sleep is disabled (SleepDisabled=1)",
        )
    sleep_match = re.search(r"(?m)^\s*sleep\s+(\d+)\b", output)
    if sleep_match:
        minutes = int(sleep_match.group(1))
        if minutes == 0:
            return CheckResult(
                name="macos_sleep_prevention",
                status="PASS",
                detail="macOS system idle sleep is disabled (sleep=0)",
            )
        return CheckResult(
            name="macos_sleep_prevention",
            status="WARN",
            detail=f"macOS system idle sleep is enabled (sleep={minutes} min); long CI jobs may disconnect if the Mac sleeps",
            remediation="Run `sudo pmset -c sleep 0 disablesleep 1` or start the runner under `caffeinate -dimsu`.",
        )
    return CheckResult(
        name="macos_sleep_prevention",
        status="WARN",
        detail="unable to determine macOS idle sleep policy from `pmset -g`",
        remediation="Verify `pmset -g` shows `sleep 0` or `SleepDisabled 1` (or run `./svc.sh start` under `caffeinate -dimsu`).",
    )


def check_macos_sleep_prevention() -> CheckResult:
    if shutil.which("pmset") is None:
        return CheckResult(
            name="macos_sleep_prevention",
            status="WARN",
            detail="pmset not found; unable to verify macOS sleep prevention on this host",
            remediation="On macOS, run `sudo pmset -c sleep 0 disablesleep 1` or start the runner under `caffeinate -dimsu`.",
        )
    proc = subprocess.run(
        ["pmset", "-g"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return CheckResult(
            name="macos_sleep_prevention",
            status="WARN",
            detail=f"`pmset -g` failed (exit {proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}",
            remediation="Verify `pmset -g` shows `sleep 0` or `SleepDisabled 1`.",
        )
    return parse_macos_pmset_sleep(proc.stdout)


def check_wsl2_root_mount_shared() -> CheckResult:
    if shutil.which("findmnt") is None:
        return CheckResult(
            name="wsl2_root_mount_shared",
            status="WARN",
            detail="findmnt not found; unable to verify '/' mount propagation",
        )
    proc = subprocess.run(
        ["findmnt", "-n", "-o", "PROPAGATION", "/"],
        capture_output=True,
        text=True,
        check=False,
    )
    prop = proc.stdout.strip()
    if proc.returncode == 0 and "shared" in prop:
        return CheckResult(
            name="wsl2_root_mount_shared",
            status="PASS",
            detail=f"root mount propagation is '{prop}' (rootless podman safe)",
        )
    return CheckResult(
        name="wsl2_root_mount_shared",
        status="WARN",
        detail=f"root mount propagation is '{prop or 'unknown'}' (expected 'shared' for rootless podman)",
        remediation='Run `sudo mount --make-rshared /` and add `command="mount --make-rshared /"` under `[boot]` in /etc/wsl.conf.',
    )


def check_wsl2_python_toolcache(work_folder: Path, wsl_cfg: dict[str, Any]) -> CheckResult:
    py_ver = str(wsl_cfg.get("tool_python_version", "3.12.3"))
    py_arch = str(wsl_cfg.get("tool_python_arch", "x64"))
    tool_base = work_folder / "_tool" / "Python" / py_ver
    py_bin = tool_base / py_arch / "bin" / "python3"
    marker = tool_base / f"{py_arch}.complete"

    if not py_bin.exists():
        return CheckResult(
            name="wsl2_python_toolcache",
            status="FAIL",
            detail=f"missing symlinked system Python at {py_bin}",
            remediation="Run provision-linux.sh --profile wsl2 to symlink _tool/Python/3.12.3/x64/bin/python* -> /usr/bin/python3.",
        )
    if not py_bin.is_symlink():
        return CheckResult(
            name="wsl2_python_toolcache",
            status="FAIL",
            detail=f"{py_bin} is not a symlink to system Python (bundled archive breaks ctypes under bwrap)",
            remediation="Replace toolcache Python binaries with symlinks to /usr/bin/python3.",
        )
    if not marker.exists():
        return CheckResult(
            name="wsl2_python_toolcache",
            status="WARN",
            detail=f"missing completion marker {marker}; actions/setup-python may overwrite the toolcache",
            remediation=f"Create empty marker file: touch {marker}",
        )
    proc = subprocess.run(
        [str(py_bin), "-c", "import ctypes; print(ctypes.__name__)"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0 or proc.stdout.strip() != "ctypes":
        return CheckResult(
            name="wsl2_python_toolcache",
            status="FAIL",
            detail=f"ctypes import failed via {py_bin}: {proc.stderr.strip() or proc.stdout.strip()}",
            remediation="Verify system python3 and re-symlink _tool/Python/3.12.3/x64/bin/python3 -> /usr/bin/python3.",
        )
    return CheckResult(
        name="wsl2_python_toolcache",
        status="PASS",
        detail=f"{py_bin} -> {os.readlink(py_bin)} verified (x64.complete present, import ctypes OK)",
    )


def locate_tool(
    tool_name: str,
    home_dir: Path,
    env: Mapping[str, str] | None = None,
) -> tuple[bool, str]:
    environ = os.environ if env is None else env
    path_str = environ.get("PATH", "")

    def find_bin(binary: str) -> str | None:
        found = shutil.which(binary, path=path_str)
        if found:
            return found
        for candidate in (home_dir / ".cargo" / "bin" / binary, home_dir / ".local" / "bin" / binary):
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return str(candidate)
        return None

    if tool_name == "kani":
        found = find_bin("cargo-kani")
        return (found is not None, found or "cargo-kani not found")

    if tool_name == "miri":
        found = find_bin("miri")
        if found:
            return True, found
        rustup = find_bin("rustup")
        if rustup:
            toolchains_proc = subprocess.run(
                [rustup, "toolchain", "list"],
                capture_output=True,
                text=True,
                check=False,
            )
            toolchains: list[str] = []
            if toolchains_proc.returncode == 0:
                for line in toolchains_proc.stdout.splitlines():
                    tc = line.split()[0] if line.split() else ""
                    if tc:
                        toolchains.append(tc)
            # Check nightly toolchains first (miri is a nightly component), then default/others.
            ordered = [tc for tc in toolchains if "nightly" in tc] + [tc for tc in toolchains if "nightly" not in tc]
            for tc in ordered:
                proc = subprocess.run(
                    [rustup, "component", "list", "--installed", "--toolchain", tc],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if proc.returncode == 0 and any("miri" in line for line in proc.stdout.splitlines()):
                    return True, f"rustup component miri ({tc})"
        return False, "rustup miri component not installed"

    if tool_name == "tla2tools":
        override = environ.get("TLA2TOOLS_JAR")
        candidates = []
        if override:
            candidates.append(Path(override))
        xdg = environ.get("XDG_DATA_HOME")
        if xdg:
            candidates.append(Path(xdg) / "tlaplus" / "tla2tools.jar")
        candidates.append(home_dir / ".local" / "share" / "tlaplus" / "tla2tools.jar")
        for cand in candidates:
            if cand.is_file():
                return True, str(cand)
        return False, "tla2tools.jar not found ($TLA2TOOLS_JAR or ~/.local/share/tlaplus/tla2tools.jar)"

    if tool_name == "tlapm":
        override = environ.get("TLAPM_BIN")
        if override and Path(override).is_file():
            return True, override
        found = find_bin("tlapm")
        return (found is not None, found or "tlapm not found")

    if tool_name == "docker-buildx":
        docker = find_bin("docker")
        if docker:
            proc = subprocess.run(
                [docker, "buildx", "version"],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                return True, proc.stdout.strip().splitlines()[0]
        return False, "docker buildx plugin not installed (required for `docker build --load`)"

    if tool_name == "system-node":
        sys_node = Path("/usr/bin/node")
        if sys_node.is_file() and os.access(sys_node, os.X_OK):
            return True, str(sys_node)
        return False, "/usr/bin/node missing (required inside bwrap Namespace sandboxes for MCP stdio E2E)"

    if tool_name == "z3":
        found = find_bin("z3")
        if found:
            return True, found
        bundled = home_dir / ".local" / "share" / "awaken-formal" / "tools" / "tlapm" / "lib" / "tlapm" / "backends" / "bin" / "z3"
        if bundled.is_file():
            return True, str(bundled)
        return False, "z3 not found"

    found = find_bin(tool_name)
    return (found is not None, found or f"{tool_name} not found")


def check_tools(required_tools: list[str], optional_tools: list[str], home_dir: Path) -> CheckResult:
    missing_req: list[str] = []
    missing_opt: list[str] = []
    for tool in required_tools:
        ok, _ = locate_tool(tool, home_dir)
        if not ok:
            missing_req.append(tool)
    for tool in optional_tools:
        ok, _ = locate_tool(tool, home_dir)
        if not ok:
            missing_opt.append(tool)

    if missing_req:
        return CheckResult(
            name="required_tools",
            status="FAIL",
            detail=f"missing required tools: {', '.join(missing_req)}"
            + (f" (optional missing: {', '.join(missing_opt)})" if missing_opt else ""),
            remediation="Install missing required tools per scripts/ci/gate_tools.json and infra/github-runners/README.md.",
        )
    if missing_opt:
        return CheckResult(
            name="required_tools",
            status="WARN",
            detail=f"all {len(required_tools)} required tools present; optional missing: {', '.join(missing_opt)}",
        )
    return CheckResult(
        name="required_tools",
        status="PASS",
        detail=f"all {len(required_tools)} required tools and {len(optional_tools)} optional tools present",
    )


def evaluate_github_runner_labels(
    runners_payload: dict[str, Any],
    expected_labels: list[str],
    runner_name: str | None = None,
) -> CheckResult:
    runners = runners_payload.get("runners")
    if not isinstance(runners, list):
        return CheckResult(
            name="github_labels",
            status="FAIL",
            detail="unexpected GitHub API response: missing 'runners' array",
        )
    target = None
    if runner_name:
        for item in runners:
            if isinstance(item, dict) and item.get("name") == runner_name:
                target = item
                break
        if target is None:
            return CheckResult(
                name="github_labels",
                status="FAIL",
                detail=f"runner '{runner_name}' not found among {len(runners)} GitHub runners",
            )
    else:
        if len(runners) == 1 and isinstance(runners[0], dict):
            target = runners[0]
        else:
            return CheckResult(
                name="github_labels",
                status="WARN",
                detail="pass --runner-name (or register .runner) to identify which GitHub runner to check",
            )

    actual_labels = {
        str(lbl.get("name", "")).lower()
        for lbl in target.get("labels", [])
        if isinstance(lbl, dict)
    }
    missing = [lbl for lbl in expected_labels if lbl.lower() not in actual_labels]
    if missing:
        return CheckResult(
            name="github_labels",
            status="FAIL",
            detail=f"runner '{target.get('name')}' missing canonical labels: {', '.join(missing)} (has: {sorted(actual_labels)})",
            remediation="Apply canonical labels via gh api PATCH /repos/awakenworks/awaken/actions/runners/<id>/labels or re-register.",
        )
    return CheckResult(
        name="github_labels",
        status="PASS",
        detail=f"runner '{target.get('name')}' has all canonical labels: {', '.join(expected_labels)}",
    )


def check_github_labels(
    repository: str,
    expected_labels: list[str],
    runner_name: str | None,
) -> CheckResult:
    if shutil.which("gh") is None:
        return CheckResult(
            name="github_labels",
            status="WARN",
            detail="gh CLI not found; skipping live GitHub label check",
        )
    proc = subprocess.run(
        ["gh", "api", f"repos/{repository}/actions/runners"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return CheckResult(
            name="github_labels",
            status="WARN",
            detail=f"gh api failed: {proc.stderr.strip()}",
        )
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        return CheckResult(
            name="github_labels",
            status="FAIL",
            detail=f"invalid JSON from gh api: {exc}",
        )
    return evaluate_github_runner_labels(payload, expected_labels, runner_name)


def reclaim_runner_space(
    runner_dir: Path,
    work_folder: Path,
    stale_diag_days: int,
    stale_temp_days: int,
    *,
    dry_run: bool = False,
    now: float | None = None,
) -> dict[str, Any]:
    """Safely prune stale _diag logs and expired _work/_temp entries only."""
    current = time.time() if now is None else now
    diag_cutoff = current - (stale_diag_days * 86400)
    temp_cutoff = current - (stale_temp_days * 86400)
    removed: list[str] = []
    reclaimed_bytes = 0

    diag_dir = runner_dir / "_diag"
    if diag_dir.is_dir():
        for entry in sorted(diag_dir.rglob("*")):
            if not entry.is_file() or entry.is_symlink():
                continue
            stat = entry.stat()
            if stat.st_mtime < diag_cutoff:
                reclaimed_bytes += stat.st_size
                removed.append(str(entry))
                if not dry_run:
                    entry.unlink(missing_ok=True)

    temp_dir = work_folder / "_temp"
    if temp_dir.is_dir():
        for entry in sorted(temp_dir.iterdir()):
            try:
                stat = entry.lstat()
            except OSError:
                continue
            if stat.st_mtime < temp_cutoff:
                if entry.is_dir() and not entry.is_symlink():
                    size = sum(p.stat().st_size for p in entry.rglob("*") if p.is_file() and not p.is_symlink())
                    reclaimed_bytes += size
                    removed.append(str(entry))
                    if not dry_run:
                        shutil.rmtree(entry, ignore_errors=True)
                else:
                    reclaimed_bytes += stat.st_size
                    removed.append(str(entry))
                    if not dry_run:
                        entry.unlink(missing_ok=True)

    return {
        "dry_run": dry_run,
        "removed_count": len(removed),
        "reclaimed_bytes": reclaimed_bytes,
        "removed_paths": removed,
    }


def _detect_runner_name(runner_dir: Path, explicit: str | None) -> str | None:
    if explicit:
        return explicit
    runner_json = runner_dir / ".runner"
    if runner_json.is_file():
        try:
            data = json.loads(runner_json.read_bytes().decode("utf-8-sig"))
            if isinstance(data.get("agentName"), str) and data["agentName"]:
                return data["agentName"]
        except (OSError, UnicodeDecodeError, json.JSONDecodeError):
            pass
    return socket.gethostname()


def run_audit(
    manifest: dict[str, Any],
    profile_name: str,
    *,
    runner_dir: Path | None = None,
    work_folder: Path | None = None,
    home_dir: Path | None = None,
    cargo_config: Path | None = None,
    pip_config: Path | None = None,
    git_config: Path | None = None,
    check_gh_labels: bool = False,
    runner_name: str | None = None,
    base_dir: Path = SCRIPT_DIR,
) -> dict[str, Any]:
    canonical = resolve_profile_name(profile_name)
    profiles = manifest.get("profiles", {})
    if canonical not in profiles:
        raise ValueError(f"Unknown profile '{profile_name}' (available: {sorted(profiles)})")

    prof = profiles[canonical]
    fleet = manifest["fleet"]
    home = (home_dir or Path.home()).resolve(strict=False)

    def expand_path(raw: str) -> Path:
        return Path(raw.replace("$HOME", str(home))).expanduser().resolve(strict=False)

    resolved_runner_dir = (runner_dir or expand_path(prof["default_runner_dir"])).resolve(strict=False)
    resolved_work_folder = (work_folder or expand_path(prof["default_work_folder"])).resolve(strict=False)
    resolved_cargo_cfg = (cargo_config or (home / ".cargo" / "config.toml")).resolve(strict=False)
    if pip_config is not None:
        resolved_pip_cfg = pip_config.resolve(strict=False)
    elif prof["os"] == "windows":
        resolved_pip_cfg = (home / "pip" / "pip.ini").resolve(strict=False)
    else:
        resolved_pip_cfg = (home / ".config" / "pip" / "pip.conf").resolve(strict=False)

    results: list[CheckResult] = []

    manifest_errors = validate_manifest(manifest, base_dir=base_dir)
    results.append(
        CheckResult(
            name="manifest_schema",
            status="FAIL" if manifest_errors else "PASS",
            detail="; ".join(manifest_errors) if manifest_errors else "manifest.toml schema and templates verified",
        )
    )

    results.append(
        check_disk_headroom(
            resolved_work_folder,
            int(prof.get("min_free_disk_gb", fleet["min_free_gb"])),
            int(prof.get("warn_free_disk_gb", fleet["warn_free_gb"])),
        )
    )
    results.append(check_work_folder_policy(resolved_work_folder, home, prof["work_folder_policy"]))
    results.append(check_runner_json(resolved_runner_dir, expected_work_folder=resolved_work_folder))
    results.append(check_cargo_config(resolved_cargo_cfg, prof["cargo_config"]))
    results.append(check_pip_config(resolved_pip_cfg, prof["pip_config"]))
    results.append(check_git_config(prof["git_config"], git_config_path=git_config))

    if canonical == "linux-wsl2":
        results.append(check_wsl2_python_toolcache(resolved_work_folder, prof["wsl2_specific"]))
        results.append(check_wsl2_root_mount_shared())
    if prof["os"] == "linux" and "cap-podman" in prof.get("labels", []):
        results.append(check_linux_user_linger())
    if prof["os"] == "macos":
        results.append(check_macos_sleep_prevention())

    results.append(check_tools(prof.get("required_tools", []), prof.get("optional_tools", []), home))

    if check_gh_labels:
        target_name = _detect_runner_name(resolved_runner_dir, runner_name)
        results.append(check_github_labels(fleet["repository"], prof["labels"], target_name))

    failed = sum(1 for r in results if r.status == "FAIL")
    warned = sum(1 for r in results if r.status == "WARN")
    return {
        "profile": canonical,
        "repository": fleet["repository"],
        "runner_dir": str(resolved_runner_dir),
        "work_folder": str(resolved_work_folder),
        "expected_labels": prof["labels"],
        "passed": failed == 0,
        "failed_count": failed,
        "warn_count": warned,
        "checks": [r.to_dict() for r in results],
    }


_GITHUB_PROXY_HINTS = (
    "connection reset",
    "recv failure",
    "failed to connect",
    "could not resolve",
    "timed out",
    "timeout",
    "ssl",
    "tls",
    "gnutls",
    "openssl",
    "http/2",
    "proxy",
    "unable to access",
)


def check_github_reachability(
    repo_url: str,
    *,
    timeout_seconds: float = 15.0,
    env: Mapping[str, str] | None = None,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> CheckResult:
    """Probe GitHub HTTPS reachability via a bounded `git ls-remote`."""
    if which_fn("git") is None:
        return CheckResult(
            name="github_https_reachability",
            status="FAIL",
            detail="git executable not found on PATH",
            remediation="Install git and ensure it is available on PATH before running CI jobs.",
        )

    probe_env = dict(os.environ if env is None else env)
    probe_env["GIT_TERMINAL_PROMPT"] = "0"
    started = time.monotonic()
    try:
        proc = run_fn(
            ["git", "ls-remote", "--exit-code", repo_url, "HEAD"],
            capture_output=True,
            text=True,
            timeout=timeout_seconds,
            check=False,
            env=probe_env,
        )
    except subprocess.TimeoutExpired:
        elapsed = time.monotonic() - started
        return CheckResult(
            name="github_https_reachability",
            status="FAIL",
            detail=f"git ls-remote timed out after {elapsed:.1f}s for {repo_url}",
            remediation=(
                "Check HTTPS proxy/network connectivity to GitHub: verify HTTPS_PROXY/HTTP_PROXY "
                "or your local proxy service is running, enforce HTTP/1.1 with "
                "`git config --global http.version HTTP/1.1`, or configure "
                "`git config --global http.https://github.com/.proxy <proxy_url>`."
            ),
        )
    except OSError as exc:
        return CheckResult(
            name="github_https_reachability",
            status="FAIL",
            detail=f"failed to execute git ls-remote: {exc}",
            remediation="Verify git installation and runner environment.",
        )

    elapsed = time.monotonic() - started
    if proc.returncode == 0:
        first_line = (proc.stdout or "").strip().splitlines()[0] if (proc.stdout or "").strip() else ""
        head_sha = first_line.split()[0][:12] if first_line.split() else "unknown"
        return CheckResult(
            name="github_https_reachability",
            status="PASS",
            detail=f"HEAD reachable at {repo_url} ({head_sha}) in {elapsed:.2f}s",
        )

    err_text = (proc.stderr or proc.stdout or "").strip()
    low = err_text.lower()
    if any(token in low for token in _GITHUB_PROXY_HINTS):
        remediation = (
            "GitHub HTTPS connection failed (connection reset/TLS/timeout). Check HTTPS_PROXY/HTTP_PROXY "
            "or local proxy daemon health, enforce HTTP/1.1 via "
            "`git config --global http.version HTTP/1.1`, or set "
            "`git config --global http.https://github.com/.proxy <proxy_url>`."
        )
    else:
        remediation = (
            f"Verify repository URL '{repo_url}' and git network/auth settings with "
            f"`git ls-remote --exit-code {repo_url} HEAD`."
        )
    return CheckResult(
        name="github_https_reachability",
        status="FAIL",
        detail=f"git ls-remote failed (exit {proc.returncode}) for {repo_url}: {err_text or 'no output'}",
        remediation=remediation,
    )


def check_preflight_disk_headroom(
    workspace_dir: Path,
    temp_dir: Path,
    min_free_gib: float,
    *,
    disk_usage_fn: Callable[[Path], Any] = shutil.disk_usage,
) -> CheckResult:
    """Verify both workspace and temp directories have >= min_free_gib free."""
    targets = (("workspace", _nearest_existing_dir(workspace_dir)), ("temp", _nearest_existing_dir(temp_dir)))
    failures: list[str] = []
    summaries: list[str] = []
    for label, probe_path in targets:
        usage = disk_usage_fn(probe_path)
        free_gib = usage.free / (1024**3)
        summaries.append(f"{label}({probe_path})={free_gib:.1f} GiB")
        if free_gib < min_free_gib:
            failures.append(f"{label} '{probe_path}' has {free_gib:.1f} GiB free (< {min_free_gib:.1f} GiB minimum)")

    if failures:
        return CheckResult(
            name="disk_headroom",
            status="FAIL",
            detail="; ".join(failures),
            remediation=(
                "Reclaim space before running CI jobs: run `python3 infra/github-runners/runner_doctor.py "
                "--profile <profile> --reclaim` or `python3 scripts/ci/reclaim_build_space.py --summary`."
            ),
        )
    return CheckResult(
        name="disk_headroom",
        status="PASS",
        detail=f"{', '.join(summaries)} (min {min_free_gib:.1f} GiB)",
    )


def check_sccache_backend_selection(
    home_dir: Path,
    *,
    env: Mapping[str, str] | None = None,
    probe: Callable[[str, float], tuple[bool, str]] | None = None,
) -> CheckResult:
    """Evaluate 3-tier sccache backend selection via select_sccache_backend.py."""
    active_env = os.environ if env is None else env
    try:
        if str(SCRIPT_DIR) not in sys.path:
            sys.path.insert(0, str(SCRIPT_DIR))
        import select_sccache_backend as ssb  # noqa: PLC0415

        is_gh_hosted = active_env.get("RUNNER_ENVIRONMENT") == "github-hosted"
        kwargs: dict[str, Any] = {"github_hosted": is_gh_hosted}
        if probe is not None:
            kwargs["probe"] = probe
        selection = ssb.select_backend(active_env, **kwargs)
    except Exception as exc:  # noqa: BLE001
        return CheckResult(
            name="sccache_backend",
            status="FAIL",
            detail=f"sccache backend selection failed: {exc}",
            remediation="Run `python3 infra/github-runners/select_sccache_backend.py --dry-run` to diagnose.",
        )

    has_bin, bin_detail = locate_tool("sccache", home_dir, env=active_env)
    if not has_bin:
        return CheckResult(
            name="sccache_backend",
            status="WARN",
            detail=f"selected tier={selection.tier} ({selection.reason}); sccache binary not found ({bin_detail})",
            remediation="Install sccache on PATH to accelerate Rust builds.",
        )
    return CheckResult(
        name="sccache_backend",
        status="PASS",
        detail=f"selected tier={selection.tier} ({selection.reason}); binary={bin_detail}",
    )


def check_container_engine(
    *,
    required: bool,
    timeout_seconds: float = 10.0,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> CheckResult:
    """Probe docker/podman daemon responsiveness when container support is required."""
    if not required:
        return CheckResult(
            name="container_engine",
            status="SKIP",
            detail="container engine probe not required (pass --require-container to enforce)",
        )

    errors: list[str] = []
    for engine in ("docker", "podman"):
        binary = which_fn(engine)
        if binary is None:
            errors.append(f"{engine}: not found")
            continue
        try:
            proc = run_fn(
                [binary, "info"],
                capture_output=True,
                text=True,
                timeout=timeout_seconds,
                check=False,
            )
        except subprocess.TimeoutExpired:
            errors.append(f"{engine}: `info` timed out after {timeout_seconds:.0f}s")
            continue
        except OSError as exc:
            errors.append(f"{engine}: {exc}")
            continue
        if proc.returncode == 0:
            return CheckResult(
                name="container_engine",
                status="PASS",
                detail=f"{engine} info succeeded ({binary})",
            )
        err_line = (proc.stderr or proc.stdout or "").strip().splitlines()
        errors.append(f"{engine}: exit {proc.returncode} ({err_line[0] if err_line else 'no output'})")

    return CheckResult(
        name="container_engine",
        status="FAIL",
        detail="no healthy container engine available (" + "; ".join(errors) + ")",
        remediation=(
            "Start Docker (`sudo systemctl start docker`) or verify rootless Podman "
            "(`sudo loginctl enable-linger $USER && podman info`)."
        ),
    )


def load_required_container_images(repo_root: Path | None = None) -> list[str]:
    """Load canonical required pinned container images from scripts/ci/gate_tools.json."""
    root = repo_root or Path(__file__).resolve().parents[2]
    gate_tools_path = root / "scripts" / "ci" / "gate_tools.json"
    if not gate_tools_path.is_file():
        return []
    data = json.loads(gate_tools_path.read_text(encoding="utf-8"))
    images: list[str] = []
    for entry in data.get("tools", []):
        if (
            isinstance(entry, dict)
            and entry.get("locate") == "container-image"
            and entry.get("requirement") == "required"
            and isinstance(entry.get("name"), str)
        ):
            images.append(entry["name"])
    return images


def check_required_container_images(
    *,
    required: bool,
    repo_root: Path | None = None,
    timeout_seconds: float = 10.0,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> CheckResult:
    """Verify all required pinned sandbox/k3d base images from gate_tools.json are cached locally."""
    if not required:
        return CheckResult(
            name="container_images",
            status="SKIP",
            detail="required container image check not enabled (pass --require-container to enforce)",
        )

    images = load_required_container_images(repo_root)
    if not images:
        return CheckResult(
            name="container_images",
            status="SKIP",
            detail="no required container-image entries declared in scripts/ci/gate_tools.json",
        )

    engine_bin: str | None = None
    engine_name = "docker"
    for candidate in ("docker", "podman"):
        binary = which_fn(candidate)
        if binary is not None:
            engine_bin = binary
            engine_name = candidate
            break
    if engine_bin is None:
        return CheckResult(
            name="container_images",
            status="FAIL",
            detail="cannot verify required container images because neither docker nor podman is on PATH",
            remediation="Install Docker or Podman, then pull all required images from scripts/ci/gate_tools.json.",
        )

    missing: list[str] = []
    for image in images:
        try:
            proc = run_fn(
                [engine_bin, "image", "inspect", image],
                capture_output=True,
                text=True,
                timeout=timeout_seconds,
                check=False,
            )
            if proc.returncode != 0:
                missing.append(image)
        except (subprocess.TimeoutExpired, OSError):
            missing.append(image)

    if not missing:
        return CheckResult(
            name="container_images",
            status="PASS",
            detail=f"all {len(images)} required pinned container images present in {engine_name}",
        )

    pull_cmds = " && ".join(f"{engine_name} pull {img}" for img in missing)
    return CheckResult(
        name="container_images",
        status="FAIL",
        detail=f"{len(missing)}/{len(images)} required pinned container image(s) missing: {', '.join(missing)}",
        remediation=f"Pre-pull missing sandbox base images before onboarding this runner: `{pull_cmds}`",
    )


def check_k3d_ready(
    *,
    required: bool,
    timeout_seconds: float = 10.0,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> CheckResult:
    """Probe `k3d version` when cluster/k3d support is required."""
    if not required:
        return CheckResult(
            name="k3d",
            status="SKIP",
            detail="k3d probe not required (pass --require-k3d to enforce)",
        )

    binary = which_fn("k3d")
    if binary is None:
        return CheckResult(
            name="k3d",
            status="FAIL",
            detail="k3d binary not found on PATH",
            remediation="Install k3d and ensure it is on PATH, then verify with `k3d version`.",
        )

    try:
        proc = run_fn(
            [binary, "version"],
            capture_output=True,
            text=True,
            timeout=timeout_seconds,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return CheckResult(
            name="k3d",
            status="FAIL",
            detail=f"`k3d version` timed out after {timeout_seconds:.0f}s",
            remediation="Inspect host health and re-run `k3d version`.",
        )
    except OSError as exc:
        return CheckResult(
            name="k3d",
            status="FAIL",
            detail=f"failed to execute k3d: {exc}",
            remediation="Reinstall k3d and verify with `k3d version`.",
        )

    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        return CheckResult(
            name="k3d",
            status="FAIL",
            detail=f"`k3d version` failed (exit {proc.returncode}): {detail}",
            remediation="Verify k3d installation and run `k3d version`.",
        )

    first_line = (proc.stdout or "").strip().splitlines()[0] if (proc.stdout or "").strip() else "ok"
    return CheckResult(
        name="k3d",
        status="PASS",
        detail=f"{first_line} ({binary})",
    )


def run_preflight_smoke(
    manifest: dict[str, Any],
    *,
    repo_url: str | None = None,
    min_free_gib: float = 20.0,
    workspace_dir: Path | None = None,
    temp_dir: Path | None = None,
    home_dir: Path | None = None,
    profile_name: str | None = None,
    require_container: bool = False,
    require_k3d: bool = False,
    git_timeout_seconds: float = 15.0,
    env: Mapping[str, str] | None = None,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    disk_usage_fn: Callable[[Path], Any] = shutil.disk_usage,
    sccache_probe: Callable[[str, float], tuple[bool, str]] | None = None,
) -> dict[str, Any]:
    """Run fast, deterministic preflight smoke checks before CI jobs execute."""
    fleet = manifest.get("fleet", {})
    resolved_repo_url = repo_url or str(fleet.get("repository_url") or "https://github.com/awakenworks/awaken")
    resolved_workspace = (workspace_dir or Path.cwd()).resolve(strict=False)
    resolved_temp = (temp_dir or Path(tempfile.gettempdir())).resolve(strict=False)
    resolved_home = (home_dir or Path.home()).resolve(strict=False)

    effective_container = require_container
    effective_k3d = require_k3d
    canonical_profile: str | None = None
    if profile_name:
        canonical_profile = resolve_profile_name(profile_name)
        prof = manifest.get("profiles", {}).get(canonical_profile)
        if not isinstance(prof, dict):
            raise ValueError(f"Unknown profile '{profile_name}' (available: {sorted(manifest.get('profiles', {}))})")
        labels = set(prof.get("labels", []))
        req_tools = set(prof.get("required_tools", []))
        if {"cap-podman", "cap-cluster"} & labels or {"docker", "podman"} & req_tools:
            effective_container = True
        if "cap-cluster" in labels or "k3d" in req_tools:
            effective_k3d = True

    results: list[CheckResult] = [
        check_github_reachability(
            resolved_repo_url,
            timeout_seconds=git_timeout_seconds,
            env=env,
            which_fn=which_fn,
            run_fn=run_fn,
        ),
        check_preflight_disk_headroom(
            resolved_workspace,
            resolved_temp,
            min_free_gib,
            disk_usage_fn=disk_usage_fn,
        ),
        check_sccache_backend_selection(
            resolved_home,
            env=env,
            probe=sccache_probe,
        ),
        check_container_engine(
            required=effective_container,
            which_fn=which_fn,
            run_fn=run_fn,
        ),
        check_required_container_images(
            required=effective_container,
            which_fn=which_fn,
            run_fn=run_fn,
        ),
        check_k3d_ready(
            required=effective_k3d,
            which_fn=which_fn,
            run_fn=run_fn,
        ),
    ]

    failed = sum(1 for r in results if r.status == "FAIL")
    warned = sum(1 for r in results if r.status == "WARN")
    return {
        "mode": "preflight-smoke",
        "profile": canonical_profile,
        "repo_url": resolved_repo_url,
        "workspace_dir": str(resolved_workspace),
        "temp_dir": str(resolved_temp),
        "min_free_gib": min_free_gib,
        "require_container": effective_container,
        "require_k3d": effective_k3d,
        "passed": failed == 0,
        "failed_count": failed,
        "warn_count": warned,
        "checks": [r.to_dict() for r in results],
    }


def run_self_test() -> int:
    sys.path.insert(0, str(SCRIPT_DIR))
    suite = unittest.defaultTestLoader.discover(str(SCRIPT_DIR), pattern="test_runner_infra.py")
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    parser.add_argument(
        "--profile",
        help=(
            "Runner profile name (linux-native-heavy, linux-wsl2, linux-base, "
            "macos-arm64, windows-x64, native-heavy, wsl2, base)"
        ),
    )
    parser.add_argument("--runner-dir", type=Path)
    parser.add_argument("--work-folder", type=Path)
    parser.add_argument("--home-dir", type=Path)
    parser.add_argument("--cargo-config", type=Path)
    parser.add_argument("--pip-config", type=Path)
    parser.add_argument("--git-config", type=Path)
    parser.add_argument("--runner-name")
    parser.add_argument("--check-github-labels", action="store_true")
    parser.add_argument("--tools-only", action="store_true", help="Verify only required/optional tools for the selected profile (fast CI preflight)")
    parser.add_argument(
        "--preflight-smoke",
        action="store_true",
        help="Run fast preflight probes (GitHub HTTPS reachability, workspace/temp disk headroom, sccache tier, optional container/k3d)",
    )
    parser.add_argument(
        "--repo-url",
        default=None,
        help="Repository HTTPS URL to probe with --preflight-smoke (defaults to manifest [fleet].repository_url)",
    )
    parser.add_argument(
        "--min-free-gib",
        type=float,
        default=20.0,
        help="Minimum required free disk GiB for workspace & temp dir in --preflight-smoke (default: 20)",
    )
    parser.add_argument(
        "--require-container",
        action="store_true",
        help="Require a healthy docker or podman engine during --preflight-smoke",
    )
    parser.add_argument(
        "--require-k3d",
        action="store_true",
        help="Require a working k3d binary during --preflight-smoke",
    )
    parser.add_argument(
        "--git-timeout-seconds",
        type=float,
        default=15.0,
        help="Timeout in seconds for GitHub reachability probe in --preflight-smoke (default: 15)",
    )
    parser.add_argument("--reclaim", action="store_true", help="Prune stale _diag and expired _work/_temp entries")
    parser.add_argument("--dry-run", action="store_true", help="Preview --reclaim actions without deleting files")
    parser.add_argument("--validate-manifest", action="store_true", help="Validate manifest.toml, templates, and shell syntax")
    parser.add_argument("--json", action="store_true", dest="as_json")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    manifest = load_manifest(args.manifest)
    base_dir = args.manifest.resolve().parent

    if args.validate_manifest:
        errors = validate_manifest(manifest, base_dir=base_dir) + validate_shell_scripts(base_dir=base_dir)
        payload = {"passed": not errors, "errors": errors}
        if args.as_json:
            print(json.dumps(payload, indent=2))
        elif errors:
            for err in errors:
                print(f"FAIL: {err}", file=sys.stderr)
        else:
            print("OK - manifest.toml, templates, and shell scripts validated.")
        return 0 if not errors else 1

    if args.preflight_smoke:
        report = run_preflight_smoke(
            manifest,
            repo_url=args.repo_url,
            min_free_gib=args.min_free_gib,
            workspace_dir=args.work_folder,
            home_dir=args.home_dir,
            profile_name=args.profile,
            require_container=args.require_container,
            require_k3d=args.require_k3d,
            git_timeout_seconds=args.git_timeout_seconds,
        )
        if args.as_json:
            print(json.dumps(report, indent=2))
        else:
            print(f"Awaken Runner Doctor — preflight-smoke passed={report['passed']}")
            print(f"  repo_url     : {report['repo_url']}")
            print(f"  workspace_dir: {report['workspace_dir']}")
            print(f"  temp_dir     : {report['temp_dir']}")
            print(f"  min_free_gib : {report['min_free_gib']}")
            for chk in report["checks"]:
                print(f"  [{chk['status']:4s}] {chk['name']}: {chk['detail']}")
                if chk.get("remediation"):
                    print(f"         remediation: {chk['remediation']}")
        return 0 if report["passed"] else 1

    if not args.profile:
        parser.error("--profile is required unless --self-test, --validate-manifest, or --preflight-smoke is specified")

    if args.tools_only:
        canonical = resolve_profile_name(args.profile)
        prof = manifest["profiles"][canonical]
        home = (args.home_dir or Path.home()).resolve(strict=False)
        tool_check = check_tools(prof.get("required_tools", []), prof.get("optional_tools", []), home)
        payload = {
            "profile": canonical,
            "passed": tool_check.status != "FAIL",
            "checks": [tool_check.to_dict()],
        }
        if args.as_json:
            print(json.dumps(payload, indent=2))
        else:
            print(f"[{tool_check.status}] {tool_check.name}: {tool_check.detail}")
            if tool_check.remediation:
                print(f"       remediation: {tool_check.remediation}")
        return 0 if payload["passed"] else 1

    reclaim_report: dict[str, Any] | None = None
    if args.reclaim:
        canonical = resolve_profile_name(args.profile)
        prof = manifest["profiles"][canonical]
        home = (args.home_dir or Path.home()).resolve(strict=False)
        rdir = (args.runner_dir or Path(prof["default_runner_dir"].replace("$HOME", str(home)))).resolve(strict=False)
        wdir = (args.work_folder or Path(prof["default_work_folder"].replace("$HOME", str(home)))).resolve(strict=False)
        reclaim_report = reclaim_runner_space(
            rdir,
            wdir,
            int(manifest["fleet"]["stale_diag_retention_days"]),
            int(manifest["fleet"].get("stale_temp_retention_days", 2)),
            dry_run=args.dry_run,
        )

    report = run_audit(
        manifest,
        args.profile,
        runner_dir=args.runner_dir,
        work_folder=args.work_folder,
        home_dir=args.home_dir,
        cargo_config=args.cargo_config,
        pip_config=args.pip_config,
        git_config=args.git_config,
        check_gh_labels=args.check_github_labels,
        runner_name=args.runner_name,
        base_dir=base_dir,
    )
    if reclaim_report is not None:
        report["reclaim"] = reclaim_report

    if args.as_json:
        print(json.dumps(report, indent=2))
    else:
        print(f"Awaken Runner Doctor — profile={report['profile']} passed={report['passed']}")
        print(f"  runner_dir : {report['runner_dir']}")
        print(f"  work_folder: {report['work_folder']}")
        print(f"  labels     : {', '.join(report['expected_labels'])}")
        for chk in report["checks"]:
            print(f"  [{chk['status']:4s}] {chk['name']}: {chk['detail']}")
            if chk.get("remediation"):
                print(f"         remediation: {chk['remediation']}")
        if reclaim_report is not None:
            print(
                f"  [RECLAIM] dry_run={reclaim_report['dry_run']} "
                f"removed={reclaim_report['removed_count']} "
                f"bytes={reclaim_report['reclaimed_bytes']}"
            )
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
