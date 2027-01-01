#!/usr/bin/env python3
"""Multi-platform health check and safe auto-reclaim utility for Awaken self-hosted runners.

Covers all runner environments declared in ``infra/github-runners/manifest.toml``:
  - Linux bare-metal (``linux-native-heavy``, ``linux-base``)
  - Linux WSL2 (``linux-wsl2``)
  - macOS arm64 (``macos-arm64``)
  - Windows x64 (``windows-x64``)

Reads all profile expectations from ``manifest.toml`` and reuses the strict
containment and active-grace-window reclaim primitives from
``scripts/ci/check_runner_disk.py``. Defaults to ``--dry-run`` safe inspection;
pass ``--apply`` to actively prune stale runner artifacts when free disk space
drops below ``--warn-free-gb``.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time
import tomllib
from pathlib import Path
from typing import Any, Callable, Mapping

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
DEFAULT_MANIFEST = SCRIPT_DIR / "manifest.toml"
SCRIPTS_CI_DIR = REPO_ROOT / "scripts" / "ci"

if str(SCRIPTS_CI_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_CI_DIR))
import check_runner_disk as runner_disk  # noqa: E402

SCHEMA_VERSION = 1
DEFAULT_MIN_FREE_GB = 40.0
DEFAULT_WARN_FREE_GB = 60.0
GIB = runner_disk.GIB
ACTIVE_GRACE_SECONDS = runner_disk.ACTIVE_GRACE_SECONDS

_WINDOWS_DRIVE_RE = re.compile(r"^[A-Za-z]:[\\/]")
_RESERVED_WORK_DIRS = frozenset({"_temp", "_tool", "_actions", "_PipelineMapping", "_update"})
_LINUX_TMP_PREFIXES = ("awaken-", "awaken_", "cargo-", "rustc", ".gate-tmp")
_DIAG_LARGE_THRESHOLD_BYTES = 5 * GIB
_CONTAINER_LARGE_THRESHOLD_BYTES = 20 * GIB
_DIAG_SCAN_MAX_FILES = 4000
_DIAG_SCAN_TIME_BUDGET_S = 0.4
_HUMAN_MAX_RECLAIM_LINES = 20


@dataclasses.dataclass(frozen=True)
class CheckResult:
    name: str
    status: str  # PASS | WARN | FAIL | SKIP
    detail: str
    remediation: str = ""
    metrics: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        payload: dict[str, Any] = {"name": self.name, "status": self.status, "detail": self.detail}
        if self.remediation:
            payload["remediation"] = self.remediation
        if self.metrics:
            payload["metrics"] = self.metrics
        return payload


LivenessProbeFn = Callable[[str, str, Path, Mapping[str, Any]], CheckResult]


def load_manifest(path: Path = DEFAULT_MANIFEST) -> dict[str, Any]:
    """Load the declarative runner fleet manifest from TOML."""
    return tomllib.loads(path.read_text(encoding="utf-8"))


def build_profile_aliases(manifest: Mapping[str, Any]) -> dict[str, str]:
    """Derive profile aliases strictly from ``manifest.toml`` without duplicating config."""
    profiles = manifest.get("profiles", {})
    aliases: dict[str, str] = {}
    if isinstance(profiles, Mapping):
        for canonical, prof in profiles.items():
            if isinstance(prof, Mapping):
                short = prof.get("short_name")
                if isinstance(short, str) and short and short not in profiles:
                    aliases[short] = canonical
        if "linux-native-heavy" in profiles:
            aliases["linux-bare-metal"] = "linux-native-heavy"
    return aliases


def resolve_profile_name(name: str, manifest: Mapping[str, Any]) -> str:
    """Resolve a canonical profile name or alias from ``manifest.toml``."""
    profiles = manifest.get("profiles", {})
    if not isinstance(profiles, Mapping) or not profiles:
        raise ValueError("manifest.toml contains no [profiles] table")
    if name in profiles:
        return name
    aliases = build_profile_aliases(manifest)
    canonical = aliases.get(name)
    if canonical and canonical in profiles:
        return canonical
    raise ValueError(
        f"Unknown runner profile {name!r} (available: {', '.join(sorted(profiles))}; "
        f"aliases: {', '.join(sorted(aliases))})"
    )


def classify_platform(canonical_profile: str, profile: Mapping[str, Any]) -> str:
    """Map a manifest profile onto one of the 4 OS/environment flavors."""
    os_name = str(profile.get("os", "")).lower()
    labels = set(profile.get("labels", []))
    if os_name == "linux":
        if "wsl2_specific" in profile or "awaken-wsl2" in labels or "wsl2" in canonical_profile:
            return "linux-wsl2"
        return "linux-bare-metal"
    if os_name == "macos":
        return "macos-arm64"
    if os_name == "windows":
        return "windows-x64"
    return f"{os_name or 'unknown'}-{profile.get('arch', 'unknown')}"


def normalize_host_os(host_platform: str | None = None) -> str:
    """Normalize Python ``sys.platform`` to manifest OS naming (linux|macos|windows)."""
    plat = (host_platform or sys.platform).lower()
    if plat.startswith("linux"):
        return "linux"
    if plat in {"darwin", "macos"}:
        return "macos"
    if plat.startswith("win") or plat in {"cygwin", "msys"}:
        return "windows"
    return plat


def detect_host_profile(
    manifest: Mapping[str, Any],
    *,
    host_platform: str | None = None,
    proc_version: str | None = None,
) -> str:
    """Auto-detect the best matching profile from ``manifest.toml`` for the current host."""
    profiles = manifest.get("profiles", {})
    host_os = normalize_host_os(host_platform)
    if host_os == "macos" and "macos-arm64" in profiles:
        return "macos-arm64"
    if host_os == "windows" and "windows-x64" in profiles:
        return "windows-x64"
    if host_os == "linux":
        version_text = proc_version
        if version_text is None:
            try:
                version_text = Path("/proc/version").read_text(encoding="utf-8", errors="ignore")
            except OSError:
                version_text = ""
        if "microsoft" in version_text.lower() and "linux-wsl2" in profiles:
            return "linux-wsl2"
        for fallback in ("linux-native-heavy", "linux-base"):
            if fallback in profiles:
                return fallback
    if isinstance(profiles, Mapping) and profiles:
        return sorted(profiles)[0]
    raise ValueError("manifest.toml contains no [profiles] table")


def resolve_thresholds(
    manifest: Mapping[str, Any],
    profile: Mapping[str, Any],
    *,
    min_free_gb: float | None = None,
    warn_free_gb: float | None = None,
) -> tuple[float, float]:
    """Resolve ``(min_free_gb, warn_free_gb)`` using CLI overrides, profile, fleet, then 40/60 GiB."""
    fleet = manifest.get("fleet", {})
    resolved_min = (
        float(min_free_gb)
        if min_free_gb is not None
        else float(profile.get("min_free_disk_gb", fleet.get("min_free_gb", DEFAULT_MIN_FREE_GB)))
    )
    resolved_warn = (
        float(warn_free_gb)
        if warn_free_gb is not None
        else float(profile.get("warn_free_disk_gb", fleet.get("warn_free_gb", DEFAULT_WARN_FREE_GB)))
    )
    return resolved_min, max(resolved_warn, resolved_min)


def _is_windows_drive_path(raw: str) -> bool:
    return bool(_WINDOWS_DRIVE_RE.match(raw))


def expand_manifest_path(raw: str, home_dir: Path) -> Path:
    """Expand ``$HOME``/``%USERPROFILE%`` without corrupting Windows drive paths on POSIX."""
    expanded = raw.replace("$HOME", str(home_dir)).replace("%USERPROFILE%", str(home_dir))
    if os.name != "nt" and _is_windows_drive_path(expanded):
        return Path(expanded)
    return Path(expanded).expanduser().resolve(strict=False)


def _has_recent_mtime_no_follow(path: Path, active_guard_ts: float) -> bool:
    """Return True if ``path`` or any non-symlink descendant has ``mtime > active_guard_ts``."""
    try:
        st = path.lstat()
    except OSError:
        return False
    if stat.S_ISLNK(st.st_mode):
        return st.st_mtime > active_guard_ts
    if st.st_mtime > active_guard_ts:
        return True
    if not stat.S_ISDIR(st.st_mode):
        return False
    for root, dirs, files in os.walk(path, followlinks=False):
        root_path = Path(root)
        safe_dirs: list[str] = []
        for name in dirs:
            try:
                dst = (root_path / name).lstat()
            except OSError:
                continue
            if stat.S_ISLNK(dst.st_mode):
                continue
            if dst.st_mtime > active_guard_ts:
                return True
            safe_dirs.append(name)
        dirs[:] = safe_dirs
        for name in files:
            try:
                fst = (root_path / name).lstat()
            except OSError:
                continue
            if not stat.S_ISLNK(fst.st_mode) and fst.st_mtime > active_guard_ts:
                return True
    return False


def _bounded_tree_size_bytes(
    path: Path,
    *,
    max_files: int = _DIAG_SCAN_MAX_FILES,
    deadline_mono: float | None = None,
) -> tuple[int, bool]:
    """Bounded read-only size measurement without following symlinks."""
    try:
        st = path.lstat()
    except OSError:
        return 0, False
    if stat.S_ISLNK(st.st_mode):
        return 0, False
    if not stat.S_ISDIR(st.st_mode):
        return st.st_size, False
    total = 0
    seen_files = 0
    for root, dirs, files in os.walk(path, followlinks=False):
        if deadline_mono is not None and time.monotonic() >= deadline_mono:
            return total, True
        root_path = Path(root)
        dirs[:] = [d for d in dirs if not (root_path / d).is_symlink()]
        for name in files:
            if seen_files >= max_files:
                return total, True
            if (seen_files & 255) == 0 and deadline_mono is not None and time.monotonic() >= deadline_mono:
                return total, True
            try:
                lst = (root_path / name).lstat()
            except OSError:
                continue
            if not stat.S_ISLNK(lst.st_mode):
                total += lst.st_size
                seen_files += 1
    return total, False


def _format_bounded_size(num_bytes: int, truncated: bool) -> str:
    return f"{'>=' if truncated else ''}{runner_disk.format_size(num_bytes)}"


def discover_runner_workspaces(runner_root: Path, explicit_path: Path | None = None) -> list[Path]:
    """Locate checkout directories strictly inside ``<runner_root>/_work`` containing ``target``."""
    work_dir = runner_root / "_work"
    if runner_root.is_symlink() or not runner_root.is_dir() or work_dir.is_symlink() or not work_dir.is_dir():
        return []
    work_resolved = work_dir.resolve()
    candidates: list[Path] = []
    seen: set[Path] = set()

    def _maybe_add(candidate: Path) -> None:
        if candidate.is_symlink() or not candidate.is_dir():
            return
        try:
            resolved = candidate.resolve()
            resolved.relative_to(work_resolved)
        except (OSError, ValueError):
            return
        if resolved == work_resolved or resolved in seen:
            return
        target = candidate / "target"
        if target.is_symlink() or target.is_dir():
            seen.add(resolved)
            candidates.append(candidate)

    if explicit_path is not None and explicit_path.exists():
        _maybe_add(explicit_path)
    for child in runner_disk._iter_children(work_dir):
        if child.name in _RESERVED_WORK_DIRS or child.name.startswith(".") or child.is_symlink() or not child.is_dir():
            continue
        _maybe_add(child)
        for grand in runner_disk._iter_children(child):
            if grand.name in _RESERVED_WORK_DIRS or grand.name.startswith(".") or grand.is_symlink() or not grand.is_dir():
                continue
            _maybe_add(grand)
    return candidates


def _is_path_strictly_inside(candidate: Path, parent: Path) -> bool:
    try:
        resolved_candidate = runner_disk.resolve_probe_path(candidate)
        resolved_parent = parent.resolve()
        resolved_candidate.relative_to(resolved_parent)
        return resolved_candidate != resolved_parent
    except (OSError, ValueError):
        return False


def _merge_reclaim_items(
    dest: list[runner_disk.ReclaimItem],
    seen_keys: set[tuple[str, str]],
    new_items: list[runner_disk.ReclaimItem],
) -> None:
    for item in new_items:
        key = (item.path, item.category)
        if key not in seen_keys:
            seen_keys.add(key)
            dest.append(item)


def _merge_skipped(dest: list[str], seen: set[str], new_messages: list[str]) -> None:
    for msg in new_messages:
        if msg not in seen:
            seen.add(msg)
            dest.append(msg)


def _run_reclaim_passes(
    *,
    runner_root: Path,
    workspace_path: Path | None,
    probe_path: Path,
    warn_free_gb: float,
    stale_diag_days: float,
    dry_run: bool,
    below_warn_before: bool,
    usage_fn: Callable[[Path], tuple[int, int]],
    now_ts: float,
    is_pid_alive: Callable[[int], bool],
) -> tuple[list[runner_disk.ReclaimItem], list[str], tuple[int, int] | None]:
    """Execute tiered safe reclaim delegating strictly to ``scripts/ci/check_runner_disk.py``."""
    items: list[runner_disk.ReclaimItem] = []
    seen_items: set[tuple[str, str]] = set()
    skipped: list[str] = []
    seen_skipped: set[str] = set()
    active_guard_ts = now_ts - ACTIVE_GRACE_SECONDS

    # Tier 1a: stale _diag logs + dead-PID .gate-tmp directories
    t1_items, t1_skipped = runner_disk.reclaim_runner_root(
        runner_root, stale_days=stale_diag_days, dry_run=dry_run, now=now_ts, is_pid_alive=is_pid_alive
    )
    _merge_reclaim_items(items, seen_items, t1_items)
    _merge_skipped(skipped, seen_skipped, t1_skipped)

    # Tier 1b: stale _work/_temp entries (>1h active grace window)
    work_dir = runner_root / "_work"
    if not runner_root.is_symlink() and runner_root.is_dir():
        if work_dir.is_symlink():
            _merge_skipped(skipped, seen_skipped, [f"{work_dir}: symlink _work root skipped"])
        elif work_dir.is_dir():
            temp_items, temp_skipped = runner_disk.reclaim_workspace_target_dir(
                work_dir, runner_root, dry_run=dry_run, now=now_ts
            )
            _merge_reclaim_items(items, seen_items, temp_items)
            work_resolved_str = str(work_dir.resolve())
            _merge_skipped(
                skipped,
                seen_skipped,
                [m for m in temp_skipped if not m.startswith(f"{work_resolved_str}: outside runner _work root")],
            )

    mid_usage: tuple[int, int] | None = None
    if dry_run:
        need_target_reclaim = below_warn_before
    else:
        mid_usage = usage_fn(probe_path)
        need_target_reclaim = (mid_usage[0] / GIB) < warn_free_gb

    if not need_target_reclaim:
        return items, skipped, mid_usage

    # Tier 2a: explicitly record containment refusal when caller passed a path outside <runner_root>/_work
    if (
        workspace_path is not None
        and not runner_root.is_symlink()
        and runner_root.is_dir()
        and work_dir.is_dir()
        and not work_dir.is_symlink()
    ):
        ws_resolved = runner_disk.resolve_probe_path(workspace_path)
        if (
            ws_resolved != runner_root.resolve()
            and ws_resolved != work_dir.resolve()
            and not _is_path_strictly_inside(workspace_path, work_dir)
        ):
            _, out_skipped = runner_disk.reclaim_workspace_target_dir(
                workspace_path, runner_root, dry_run=True, now=now_ts
            )
            _merge_skipped(skipped, seen_skipped, out_skipped)

    # Tier 2b: stale runner-contained target/ directories strictly under <runner_root>/_work
    tier2_mutated = False
    for ws in discover_runner_workspaces(runner_root, explicit_path=workspace_path):
        target_dir = ws / "target"
        if not target_dir.is_symlink() and target_dir.is_dir() and _has_recent_mtime_no_follow(target_dir, active_guard_ts):
            _merge_skipped(
                skipped,
                seen_skipped,
                [f"{target_dir}: active workspace target modified within 1h grace window preserved"],
            )
            continue
        ws_items, ws_skipped = runner_disk.reclaim_workspace_target_dir(ws, runner_root, dry_run=dry_run, now=now_ts)
        _merge_reclaim_items(items, seen_items, ws_items)
        _merge_skipped(skipped, seen_skipped, ws_skipped)
        if not dry_run and any(i.deleted for i in ws_items):
            tier2_mutated = True
            mid_usage = usage_fn(probe_path)
            if (mid_usage[0] / GIB) >= warn_free_gb:
                break

    if not dry_run and not tier2_mutated and mid_usage is None:
        mid_usage = usage_fn(probe_path)
    return items, skipped, mid_usage


def probe_runner_liveness(
    canonical_profile: str,
    platform_kind: str,
    runner_root: Path,
    profile: Mapping[str, Any],
    *,
    require_active: bool = False,
    host_platform: str | None = None,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> CheckResult:
    """Probe runner service/process liveness with OS-specific checks (mockable for tests)."""
    target_os = str(profile.get("os", "")).lower()
    current_os = normalize_host_os(host_platform)
    if target_os and current_os != target_os:
        return CheckResult(
            name="runner_liveness",
            status="SKIP",
            detail=f"host OS is '{current_os}', skipping live '{target_os}' service probe for '{canonical_profile}'",
        )

    registered = (runner_root / ".runner").is_file()
    signals: list[str] = []

    def _safe_run(cmd: list[str]) -> subprocess.CompletedProcess[str] | None:
        try:
            return run_fn(cmd, capture_output=True, text=True, timeout=5.0, check=False)
        except (OSError, subprocess.TimeoutExpired):
            return None

    if platform_kind in {"linux-bare-metal", "linux-wsl2"}:
        systemctl = which_fn("systemctl")
        if systemctl:
            for scope_args in (["--user", "is-active", "awaken-github-runner.service"], ["is-active", "awaken-github-runner.service"]):
                proc = _safe_run([systemctl, *scope_args])
                if proc is not None and proc.returncode == 0 and proc.stdout.strip() == "active":
                    scope = "user" if "--user" in scope_args else "system"
                    signals.append(f"systemd({scope}):awaken-github-runner.service=active")
            for scope_args in (
                ["--user", "list-units", "--type=service", "--state=running", "actions.runner.*", "--no-legend"],
                ["list-units", "--type=service", "--state=running", "actions.runner.*", "--no-legend"],
            ):
                proc = _safe_run([systemctl, *scope_args])
                if proc is not None and proc.returncode == 0 and proc.stdout.strip():
                    signals.append(f"systemd:{proc.stdout.strip().splitlines()[0].split()[0]}=running")
        pgrep = which_fn("pgrep")
        if pgrep:
            proc = _safe_run([pgrep, "-f", "Runner.Listener"])
            if proc is not None and proc.returncode == 0 and proc.stdout.strip():
                pids = [line.strip() for line in proc.stdout.splitlines() if line.strip().isdigit()]
                if pids:
                    signals.append(f"Runner.Listener(pid={','.join(pids)})")
        remediation = (
            "Start or restart the Linux runner service: `systemctl --user restart awaken-github-runner.service` "
            "(or `sudo systemctl restart actions.runner.*.service`)."
        )
    elif platform_kind == "macos-arm64":
        launchctl = which_fn("launchctl")
        if launchctl:
            proc = _safe_run([launchctl, "list"])
            if proc is not None and proc.returncode == 0:
                for line in proc.stdout.splitlines():
                    if "actions.runner" in line or "com.awaken.github-runner" in line:
                        parts = line.split()
                        if parts and parts[0].isdigit():
                            signals.append(f"launchd:{parts[-1]}(pid={parts[0]})")
        pgrep = which_fn("pgrep")
        if pgrep:
            proc = _safe_run([pgrep, "-f", "Runner.Listener"])
            if proc is not None and proc.returncode == 0 and proc.stdout.strip():
                pids = [line.strip() for line in proc.stdout.splitlines() if line.strip().isdigit()]
                if pids:
                    signals.append(f"Runner.Listener(pid={','.join(pids)})")
        remediation = f"Check macOS runner LaunchAgent (`cd {runner_root} && ./svc.sh status && ./svc.sh start`) and `pmset -g`."
    elif platform_kind == "windows-x64":
        ps = which_fn("powershell") or which_fn("pwsh")
        if ps:
            proc = _safe_run([
                ps, "-NoProfile", "-Command",
                "Get-Service -Name 'actions.runner.*' -ErrorAction SilentlyContinue | "
                "Where-Object {$_.Status -eq 'Running'} | Select-Object -ExpandProperty Name",
            ])
            if proc is not None and proc.returncode == 0 and proc.stdout.strip():
                for svc in (line.strip() for line in proc.stdout.splitlines() if line.strip()):
                    signals.append(f"win-service:{svc}=Running")
        tasklist = which_fn("tasklist")
        if tasklist:
            proc = _safe_run([tasklist, "/FI", "IMAGENAME eq Runner.Listener.exe", "/NH"])
            if proc is not None and proc.returncode == 0 and "Runner.Listener.exe" in proc.stdout:
                signals.append("Runner.Listener.exe=running")
        remediation = "Check Windows runner service (`Get-Service actions.runner.*`) and restart with `Restart-Service`."
    else:
        remediation = f"Verify runner service is running for profile '{canonical_profile}'."

    if signals:
        return CheckResult(
            name="runner_liveness",
            status="PASS",
            detail=f"runner active ({'; '.join(signals)})",
            metrics={"active": True, "registered": registered, "signals": signals},
        )
    if registered or require_active:
        return CheckResult(
            name="runner_liveness",
            status="FAIL",
            detail=f"runner service/process not active for '{canonical_profile}' at {runner_root}",
            remediation=remediation,
            metrics={"active": False, "registered": registered, "signals": []},
        )
    return CheckResult(
        name="runner_liveness",
        status="WARN",
        detail=f"no active runner service/process detected and {runner_root / '.runner'} is absent",
        remediation=remediation,
        metrics={"active": False, "registered": False, "signals": []},
    )


def _dir_size_and_stale_count(
    directory: Path,
    *,
    cutoff_ts: float,
    prefixes: tuple[str, ...] | None = None,
    max_files: int = _DIAG_SCAN_MAX_FILES,
    time_budget_s: float = _DIAG_SCAN_TIME_BUDGET_S,
) -> tuple[int, int, int, bool]:
    """Return ``(total_bytes, total_entries, stale_entries, truncated)`` without following symlinks."""
    if directory.is_symlink() or not directory.is_dir():
        return 0, 0, 0, False
    deadline = time.monotonic() + time_budget_s
    total_bytes = total_entries = stale_entries = 0
    truncated = False
    remaining_files = max_files
    for child in runner_disk._iter_children(directory):
        if (prefixes and not child.name.startswith(prefixes)) or child.is_symlink():
            continue
        total_entries += 1
        try:
            if child.lstat().st_mtime <= cutoff_ts:
                stale_entries += 1
        except OSError:
            pass
        if truncated:
            continue
        if time.monotonic() >= deadline or remaining_files <= 0:
            truncated = True
            continue
        child_bytes, child_trunc = _bounded_tree_size_bytes(child, max_files=remaining_files, deadline_mono=deadline)
        total_bytes += child_bytes
        if child_trunc:
            truncated = True
        else:
            remaining_files = max(0, remaining_files - 1)
    return total_bytes, total_entries, stale_entries, truncated


def _linux_container_storage_diagnostic(
    *,
    home_dir: Path,
    disk_below_warn: bool,
    same_os: bool,
    which_fn: Callable[[str], str | None],
    run_fn: Callable[..., subprocess.CompletedProcess[str]],
) -> CheckResult:
    """Read-only diagnostic of rootless Podman storage and Docker disk footprint."""
    podman_storage = home_dir / ".local" / "share" / "containers" / "storage"
    podman_bytes, podman_trunc = (
        _bounded_tree_size_bytes(podman_storage, deadline_mono=time.monotonic() + _DIAG_SCAN_TIME_BUDGET_S)
        if (podman_storage.is_dir() and not podman_storage.is_symlink())
        else (0, False)
    )
    docker_summary = ""
    if same_os:
        docker_bin = which_fn("docker")
        if docker_bin:
            try:
                proc = run_fn(
                    [docker_bin, "system", "df", "--format", "{{.Type}}:{{.Size}}(reclaimable={{.Reclaimable}})"],
                    capture_output=True, text=True, timeout=5.0, check=False,
                )
                if proc.returncode == 0 and proc.stdout.strip():
                    docker_summary = "; ".join(line.strip() for line in proc.stdout.splitlines() if line.strip())
            except (OSError, subprocess.TimeoutExpired):
                docker_summary = "docker system df unavailable"
    pressure = disk_below_warn and (podman_bytes >= _CONTAINER_LARGE_THRESHOLD_BYTES or bool(docker_summary))
    detail = f"rootless podman storage={_format_bounded_size(podman_bytes, podman_trunc)}"
    if docker_summary:
        detail += f", docker={docker_summary}"
    return CheckResult(
        name="linux_container_storage",
        status="WARN" if pressure else "PASS",
        detail=detail,
        remediation=(
            "Prune unused container build caches when idle: `docker builder prune --filter until=168h` "
            "or `podman system prune --filter until=168h`."
            if pressure else ""
        ),
        metrics={"podman_storage_bytes": podman_bytes, "docker_df": docker_summary, "truncated": podman_trunc},
    )


def collect_os_diagnostics(
    canonical_profile: str,
    platform_kind: str,
    profile: Mapping[str, Any],
    manifest: Mapping[str, Any],
    *,
    runner_root: Path,
    work_folder: Path,
    home_dir: Path,
    now_ts: float,
    disk_below_warn: bool,
    host_platform: str | None = None,
    env: Mapping[str, str] | None = None,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> list[CheckResult]:
    """Collect read-only stale build/container/temp directory diagnostics tailored per OS."""
    fleet = manifest.get("fleet", {})
    stale_temp_days = float(fleet.get("stale_temp_retention_days", 2))
    temp_cutoff_ts = now_ts - max(stale_temp_days * 86400.0, ACTIVE_GRACE_SECONDS)
    active_env = os.environ if env is None else env
    same_os = normalize_host_os(host_platform) == str(profile.get("os", "")).lower()
    results: list[CheckResult] = []

    # Common runner workspace & stale artifact diagnostics
    diag_b, diag_n, diag_stale, diag_tr = _dir_size_and_stale_count(runner_root / "_diag", cutoff_ts=temp_cutoff_ts)
    temp_b, temp_n, temp_stale, temp_tr = _dir_size_and_stale_count(work_folder / "_temp", cutoff_ts=temp_cutoff_ts)
    workspaces = discover_runner_workspaces(runner_root)
    target_b = 0
    target_tr = False
    target_deadline = time.monotonic() + _DIAG_SCAN_TIME_BUDGET_S
    for ws in workspaces:
        tdir = ws / "target"
        if tdir.is_dir() and not tdir.is_symlink():
            tb, tt = _bounded_tree_size_bytes(tdir, deadline_mono=target_deadline)
            target_b += tb
            target_tr = target_tr or tt
    has_reclaimable_artifacts = diag_stale > 0 or temp_stale > 0 or target_b > 0
    results.append(CheckResult(
        name="runner_workspace_artifacts",
        status="WARN" if (disk_below_warn and has_reclaimable_artifacts) else "PASS",
        detail=(
            f"_diag={_format_bounded_size(diag_b, diag_tr)} ({diag_stale}/{diag_n} stale), "
            f"_work/_temp={_format_bounded_size(temp_b, temp_tr)} ({temp_stale}/{temp_n} stale), "
            f"runner targets={_format_bounded_size(target_b, target_tr)} across {len(workspaces)} checkout(s)"
        ),
        remediation=(
            f"Run `python3 infra/github-runners/runner_health.py --profile {canonical_profile} "
            f"--runner-root {runner_root} --apply` to safely reclaim stale artifacts."
            if (disk_below_warn and has_reclaimable_artifacts) else ""
        ),
        metrics={
            "diag_bytes": diag_b, "diag_stale_entries": diag_stale,
            "temp_bytes": temp_b, "temp_stale_entries": temp_stale,
            "workspace_target_bytes": target_b, "workspace_count": len(workspaces),
            "truncated": diag_tr or temp_tr or target_tr,
        },
    ))

    # OS-tailored diagnostics
    if platform_kind == "linux-bare-metal":
        cargo_cfg = profile.get("cargo_config", {})
        build_dir_raw = str(cargo_cfg.get("build_dir", "")) if isinstance(cargo_cfg, Mapping) else ""
        if build_dir_raw:
            build_dir_path = expand_manifest_path(build_dir_raw.split("{", 1)[0].rstrip("/") or build_dir_raw, home_dir)
            b_b, b_n, b_stale, b_tr = _dir_size_and_stale_count(build_dir_path, cutoff_ts=temp_cutoff_ts)
            results.append(CheckResult(
                name="linux_cargo_intermediates",
                status="WARN" if (disk_below_warn and b_b >= _DIAG_LARGE_THRESHOLD_BYTES) else "PASS",
                detail=f"{build_dir_path}: {_format_bounded_size(b_b, b_tr)} ({b_stale}/{b_n} stale entries)",
                remediation=(
                    "Run `python3 scripts/ci/reclaim_build_space.py --dry-run` to inspect stale Cargo intermediates."
                    if (disk_below_warn and b_b >= _DIAG_LARGE_THRESHOLD_BYTES) else ""
                ),
                metrics={"path": str(build_dir_path), "bytes": b_b, "stale_entries": b_stale, "truncated": b_tr},
            ))
        if {"cap-podman", "cap-cluster"} & set(profile.get("labels", [])):
            results.append(_linux_container_storage_diagnostic(
                home_dir=home_dir, disk_below_warn=disk_below_warn, same_os=same_os, which_fn=which_fn, run_fn=run_fn,
            ))
        else:
            results.append(CheckResult(
                name="linux_container_storage",
                status="SKIP",
                detail=f"profile '{canonical_profile}' has no container capability labels (cap-podman/cap-cluster)",
            ))
        tmp_env = active_env.get("TMPDIR")
        tmp_root = Path(tmp_env) if tmp_env else (Path("/tmp") if same_os else (home_dir / "tmp"))
        t_b, t_n, t_stale, t_tr = _dir_size_and_stale_count(tmp_root, cutoff_ts=temp_cutoff_ts, prefixes=_LINUX_TMP_PREFIXES)
        results.append(CheckResult(
            name="linux_stale_temp",
            status="WARN" if (disk_below_warn and t_stale > 0) else "PASS",
            detail=f"{tmp_root} Awaken/Cargo temp dirs: {_format_bounded_size(t_b, t_tr)} ({t_stale}/{t_n} stale)",
            remediation=f"Inspect stale temporary directories under {tmp_root} when no job is running." if (disk_below_warn and t_stale > 0) else "",
            metrics={"path": str(tmp_root), "bytes": t_b, "stale_entries": t_stale, "truncated": t_tr},
        ))

    elif platform_kind == "linux-wsl2":
        wsl_cfg = profile.get("wsl2_specific", {})
        distro = str(wsl_cfg.get("windows_wsl_distro", "awaken-wsl-runner"))
        memory = str(wsl_cfg.get("wslconfig_memory", "20GB"))
        results.append(CheckResult(
            name="wsl2_vhdx_and_storage",
            status="WARN" if disk_below_warn else "PASS",
            detail=(
                f"WSL2 distro '{distro}' (memory={memory}, sparseVhd=true); "
                + ("free space below warn — compact ext4.vhdx after reclaiming runner artifacts" if disk_below_warn else "disk headroom within healthy bounds")
            ),
            remediation=(
                "From Windows elevated PowerShell, run `wsl --shutdown` and verify `sparseVhd=true` in `%USERPROFILE%\\.wslconfig`."
                if disk_below_warn else ""
            ),
            metrics={"wsl_distro": distro, "wsl_memory": memory},
        ))
        results.append(_linux_container_storage_diagnostic(
            home_dir=home_dir, disk_below_warn=disk_below_warn, same_os=same_os, which_fn=which_fn, run_fn=run_fn,
        ))
        tmp_env = active_env.get("TMPDIR")
        tmp_root = Path(tmp_env) if tmp_env else (Path("/tmp") if same_os else (home_dir / "tmp"))
        t_b, t_n, t_stale, t_tr = _dir_size_and_stale_count(tmp_root, cutoff_ts=temp_cutoff_ts, prefixes=_LINUX_TMP_PREFIXES)
        results.append(CheckResult(
            name="wsl2_stale_temp",
            status="WARN" if (disk_below_warn and t_stale > 0) else "PASS",
            detail=f"{tmp_root} Awaken/Cargo temp dirs: {_format_bounded_size(t_b, t_tr)} ({t_stale}/{t_n} stale)",
            remediation=f"Inspect stale temporary directories under {tmp_root} when no CI job is active." if (disk_below_warn and t_stale > 0) else "",
            metrics={"path": str(tmp_root), "bytes": t_b, "stale_entries": t_stale, "truncated": t_tr},
        ))

    elif platform_kind == "macos-arm64":
        derived_data = home_dir / "Library" / "Developer" / "Xcode" / "DerivedData"
        brew_cache = home_dir / "Library" / "Caches" / "Homebrew"
        dd_b, dd_n, dd_stale, dd_tr = _dir_size_and_stale_count(derived_data, cutoff_ts=temp_cutoff_ts)
        bw_b, bw_n, bw_stale, bw_tr = _dir_size_and_stale_count(brew_cache, cutoff_ts=temp_cutoff_ts)
        cache_pressure = disk_below_warn and (dd_b + bw_b) >= _DIAG_LARGE_THRESHOLD_BYTES
        results.append(CheckResult(
            name="macos_build_caches",
            status="WARN" if cache_pressure else "PASS",
            detail=(
                f"Xcode DerivedData={_format_bounded_size(dd_b, dd_tr)} ({dd_stale}/{dd_n} stale), "
                f"Homebrew cache={_format_bounded_size(bw_b, bw_tr)} ({bw_stale}/{bw_n} stale)"
            ),
            remediation="Reclaim macOS caches when idle: `brew cleanup --prune=7` and prune stale Xcode DerivedData." if cache_pressure else "",
            metrics={"xcode_derived_data_bytes": dd_b, "homebrew_cache_bytes": bw_b, "truncated": dd_tr or bw_tr},
        ))
        launch_agents = home_dir / "Library" / "LaunchAgents"
        installed = next(
            (p for p in (launch_agents / "com.awaken.runner-health.plist", launch_agents / "com.awaken.runner-disk-guard.plist") if p.is_file()),
            None,
        )
        results.append(CheckResult(
            name="macos_maintenance_launchagent",
            status="PASS" if installed else ("SKIP" if not same_os else "WARN"),
            detail=f"LaunchAgent installed at {installed}" if installed else "no Awaken health LaunchAgent installed in ~/Library/LaunchAgents",
            remediation=(
                "Install infra/github-runners/templates/com.awaken.runner-health.plist to ~/Library/LaunchAgents/ "
                "and bootstrap via `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.awaken.runner-health.plist`."
                if (same_os and not installed) else ""
            ),
        ))

    elif platform_kind == "windows-x64":
        win_temp_raw = active_env.get("TEMP") or active_env.get("TMP")
        win_temp = Path(win_temp_raw) if win_temp_raw else (home_dir / "AppData" / "Local" / "Temp")
        wt_b, wt_n, wt_stale, wt_tr = _dir_size_and_stale_count(win_temp, cutoff_ts=temp_cutoff_ts, prefixes=_LINUX_TMP_PREFIXES)
        cc_b, cc_n, cc_stale, cc_tr = _dir_size_and_stale_count(home_dir / ".cargo" / "registry" / "cache", cutoff_ts=temp_cutoff_ts)
        win_pressure = disk_below_warn and (wt_stale > 0 or cc_b >= _DIAG_LARGE_THRESHOLD_BYTES)
        results.append(CheckResult(
            name="windows_temp_and_cargo_cache",
            status="WARN" if win_pressure else "PASS",
            detail=(
                f"Temp({win_temp}) Awaken/Cargo={_format_bounded_size(wt_b, wt_tr)} ({wt_stale}/{wt_n} stale), "
                f"Cargo registry cache={_format_bounded_size(cc_b, cc_tr)} ({cc_stale}/{cc_n} stale)"
            ),
            remediation=(
                "Run `python infra/github-runners/runner_health.py --profile windows-x64 --apply` "
                "or compact WSL2 VHDX via `wsl --shutdown`."
                if win_pressure else ""
            ),
            metrics={"temp_path": str(win_temp), "temp_bytes": wt_b, "cargo_cache_bytes": cc_b, "truncated": wt_tr or cc_tr},
        ))
        policy = profile.get("work_folder_policy", {})
        must_outside_home = bool(policy.get("must_be_outside_home", True))
        inside_home = _is_path_strictly_inside(work_folder, home_dir) or (work_folder == home_dir)
        results.append(CheckResult(
            name="windows_work_folder_isolation",
            status="WARN" if (must_outside_home and inside_home) else "PASS",
            detail=(
                f"work_folder '{work_folder}' is inside user profile '{home_dir}' (risks MAX_PATH and ancestor .cargo/config.toml)"
                if (must_outside_home and inside_home)
                else f"work_folder '{work_folder}' obeys short-path / profile-isolation policy"
            ),
            remediation=f"Relocate work_folder to '{policy.get('recommended_path', 'C:\\\\actions-runner\\\\_work')}'." if (must_outside_home and inside_home) else "",
        ))

    return results


def run_health_check(
    manifest: Mapping[str, Any],
    profile_name: str,
    *,
    path: Path | None = None,
    runner_root: Path | None = None,
    work_folder: Path | None = None,
    home_dir: Path | None = None,
    min_free_gb: float | None = None,
    warn_free_gb: float | None = None,
    stale_days: float | None = None,
    apply: bool = False,
    fail_on_warn: bool = False,
    require_runner_active: bool = False,
    usage_fn: Callable[[Path], tuple[int, int]] | None = None,
    now: float | None = None,
    is_pid_alive: Callable[[int], bool] | None = None,
    liveness_probe: LivenessProbeFn | None = None,
    host_platform: str | None = None,
    env: Mapping[str, str] | None = None,
    which_fn: Callable[[str], str | None] = shutil.which,
    run_fn: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
) -> tuple[int, dict[str, Any]]:
    """Run full multi-platform runner health check and optional safe auto-reclaim."""
    canonical = resolve_profile_name(profile_name, manifest)
    profile = manifest["profiles"][canonical]
    fleet = manifest.get("fleet", {})
    platform_kind = classify_platform(canonical, profile)
    resolved_home = (home_dir or Path.home()).resolve(strict=False)

    resolved_runner_root = (
        runner_root.expanduser().resolve(strict=False)
        if runner_root is not None
        else expand_manifest_path(str(profile["default_runner_dir"]), resolved_home)
    )
    if work_folder is not None:
        resolved_work_folder = work_folder.expanduser().resolve(strict=False)
    elif runner_root is not None:
        resolved_work_folder = (resolved_runner_root / "_work").resolve(strict=False)
    else:
        resolved_work_folder = expand_manifest_path(str(profile["default_work_folder"]), resolved_home)

    if path is not None:
        probe_path = path.expanduser().resolve(strict=False)
    elif os.name != "nt" and _is_windows_drive_path(str(resolved_work_folder)):
        probe_path = Path.cwd().resolve(strict=False)
    else:
        probe_path = resolved_work_folder

    eff_min_gb, eff_warn_gb = resolve_thresholds(manifest, profile, min_free_gb=min_free_gb, warn_free_gb=warn_free_gb)
    eff_stale_days = float(stale_days) if stale_days is not None else float(fleet.get("stale_diag_retention_days", 7))

    disk_usage = usage_fn or runner_disk.disk_usage_bytes
    pid_alive = is_pid_alive or runner_disk.pid_is_alive
    now_ts = time.time() if now is None else now
    dry_run = not apply

    free_before_bytes, total_before_bytes = disk_usage(probe_path)
    free_before_gb = free_before_bytes / GIB
    below_warn_before = free_before_gb < eff_warn_gb

    reclaim_items: list[runner_disk.ReclaimItem] = []
    skipped_items: list[str] = []
    reclaim_attempted = False
    after_usage: tuple[int, int] | None = None

    if dry_run or below_warn_before:
        reclaim_attempted = below_warn_before
        reclaim_items, skipped_items, after_usage = _run_reclaim_passes(
            runner_root=resolved_runner_root,
            workspace_path=path.expanduser().resolve(strict=False) if path is not None else None,
            probe_path=probe_path,
            warn_free_gb=eff_warn_gb,
            stale_diag_days=eff_stale_days,
            dry_run=dry_run,
            below_warn_before=below_warn_before,
            usage_fn=disk_usage,
            now_ts=now_ts,
            is_pid_alive=pid_alive,
        )

    free_after_bytes, total_after_bytes = (
        (free_before_bytes, total_before_bytes) if (dry_run or not reclaim_attempted or after_usage is None) else after_usage
    )
    free_after_gb = free_after_bytes / GIB
    total_after_gb = total_after_bytes / GIB
    reclaimable_bytes = sum(item.bytes for item in reclaim_items)
    reclaimed_bytes = sum(item.bytes for item in reclaim_items if item.deleted)
    resolved_probe_display = str(runner_disk.resolve_probe_path(probe_path))

    if free_after_gb < eff_min_gb:
        disk_check = CheckResult(
            name="disk_headroom",
            status="FAIL",
            detail=f"{resolved_probe_display} has {free_after_gb:.2f} GiB free / {total_after_gb:.2f} GiB total (< {eff_min_gb:.1f} GiB minimum; warn {eff_warn_gb:.1f} GiB)",
            remediation=f"Run `python3 infra/github-runners/runner_health.py --profile {canonical} --runner-root {resolved_runner_root} --apply` or `python3 scripts/ci/reclaim_build_space.py --dry-run`.",
        )
    elif free_after_gb < eff_warn_gb:
        disk_check = CheckResult(
            name="disk_headroom",
            status="WARN",
            detail=f"{resolved_probe_display} has {free_after_gb:.2f} GiB free / {total_after_gb:.2f} GiB total (< {eff_warn_gb:.1f} GiB warning threshold; min {eff_min_gb:.1f} GiB)",
            remediation=f"Run `python3 infra/github-runners/runner_health.py --profile {canonical} --runner-root {resolved_runner_root} --apply` before heavy CI gates.",
        )
    else:
        disk_check = CheckResult(
            name="disk_headroom",
            status="PASS",
            detail=f"{resolved_probe_display} has {free_after_gb:.2f} GiB free / {total_after_gb:.2f} GiB total (min {eff_min_gb:.1f} GiB, warn {eff_warn_gb:.1f} GiB)",
        )

    liveness_check = (
        liveness_probe(canonical, platform_kind, resolved_runner_root, profile)
        if liveness_probe is not None
        else probe_runner_liveness(
            canonical, platform_kind, resolved_runner_root, profile,
            require_active=require_runner_active, host_platform=host_platform, which_fn=which_fn, run_fn=run_fn,
        )
    )
    diagnostics = collect_os_diagnostics(
        canonical, platform_kind, profile, manifest,
        runner_root=resolved_runner_root, work_folder=resolved_work_folder, home_dir=resolved_home,
        now_ts=now_ts, disk_below_warn=(free_after_gb < eff_warn_gb),
        host_platform=host_platform, env=env, which_fn=which_fn, run_fn=run_fn,
    )

    all_checks = [disk_check, liveness_check, *diagnostics]
    if any(c.status == "FAIL" for c in all_checks):
        overall_status, exit_code = "fail", 1
    elif any(c.status == "WARN" for c in all_checks):
        overall_status, exit_code = "warn", (2 if fail_on_warn else 0)
    else:
        overall_status, exit_code = "ok", 0

    report: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "profile": canonical,
        "platform_kind": platform_kind,
        "os": str(profile.get("os", "")),
        "arch": str(profile.get("arch", "")),
        "host_class": str(profile.get("host_class", "")),
        "repository": str(fleet.get("repository", "")),
        "labels": list(profile.get("labels", [])),
        "mode": "dry-run" if dry_run else "apply",
        "status": overall_status,
        "exit_code": exit_code,
        "path": resolved_probe_display,
        "runner_root": str(resolved_runner_root),
        "work_folder": str(resolved_work_folder),
        "disk": {
            "status": disk_check.status.lower(),
            "path": resolved_probe_display,
            "free_bytes": free_after_bytes,
            "total_bytes": total_after_bytes,
            "free_gb": round(free_after_gb, 2),
            "total_gb": round(total_after_gb, 2),
            "free_before_gb": round(free_before_gb, 2),
            "min_free_gb": eff_min_gb,
            "warn_free_gb": eff_warn_gb,
        },
        "reclaim": {
            "mode": "dry-run" if dry_run else "apply",
            "dry_run": dry_run,
            "triggered": below_warn_before,
            "attempted": reclaim_attempted,
            "stale_days": eff_stale_days,
            "active_grace_seconds": ACTIVE_GRACE_SECONDS,
            "reclaimable_bytes": reclaimable_bytes,
            "reclaimed_bytes": reclaimed_bytes,
            "item_count": len(reclaim_items),
            "items": [dataclasses.asdict(item) for item in reclaim_items],
            "skipped_items": skipped_items,
        },
        "liveness": liveness_check.to_dict(),
        "diagnostics": [d.to_dict() for d in diagnostics],
        "checks": [c.to_dict() for c in all_checks],
        "remediation": [c.remediation for c in all_checks if c.remediation],
    }
    return exit_code, report


def render_human_summary(report: Mapping[str, Any]) -> str:
    """Render a concise human-readable report suitable for logs and interactive runs."""
    disk, reclaim = report["disk"], report["reclaim"]
    lines = [
        f"Awaken Runner Health [{str(report['status']).upper()}] profile={report['profile']} "
        f"({report['platform_kind']}, {report['os']}/{report['arch']}) mode={report['mode']}",
        f"  disk       : {disk['free_gb']:.2f} GiB free / {disk['total_gb']:.2f} GiB total "
        f"at {disk['path']} (min {disk['min_free_gb']:.1f} GiB, warn {disk['warn_free_gb']:.1f} GiB)",
        f"  runner_root: {report['runner_root']} (work_folder: {report['work_folder']})",
    ]
    if reclaim["dry_run"]:
        lines.append(
            f"  reclaim    : dry-run preview — {runner_disk.format_size(reclaim['reclaimable_bytes'])} "
            f"reclaimable across {reclaim['item_count']} item(s) (below_warn={reclaim['triggered']})"
        )
    else:
        lines.append(
            f"  reclaim    : apply — reclaimed {runner_disk.format_size(reclaim['reclaimed_bytes'])} "
            f"across {reclaim['item_count']} item(s) (triggered={reclaim['triggered']})"
        )
    items = reclaim["items"]
    for item in items[:_HUMAN_MAX_RECLAIM_LINES]:
        action = "deleted" if item["deleted"] else "would-delete"
        lines.append(f"    - [{action}] {item['path']} ({runner_disk.format_size(item['bytes'])}, {item['category']})")
    if len(items) > _HUMAN_MAX_RECLAIM_LINES:
        lines.append(f"    ... and {len(items) - _HUMAN_MAX_RECLAIM_LINES} more item(s) (pass --json for full list)")
    for chk in report["checks"]:
        lines.append(f"  [{chk['status']:4s}] {chk['name']}: {chk['detail']}")
        if chk.get("remediation"):
            lines.append(f"         remediation: {chk['remediation']}")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="runner_health.py", description=__doc__, allow_abbrev=False)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST, help="Path to runner manifest.toml")
    parser.add_argument(
        "--profile", default=None,
        help="Runner profile from manifest.toml (linux-native-heavy, linux-wsl2, linux-base, macos-arm64, windows-x64, or alias)",
    )
    parser.add_argument("--path", type=Path, default=None, help="Target path whose filesystem free space is checked")
    parser.add_argument("--runner-root", type=Path, default=None, help="Runner root eligible for safe _diag/_work reclaim")
    parser.add_argument("--work-folder", type=Path, default=None, help="Override runner _work folder path")
    parser.add_argument("--home-dir", type=Path, default=None, help="Override home directory for diagnostics/expansion")
    parser.add_argument("--min-free-gb", type=float, default=None, help="Fail-closed minimum free GiB (default: profile or 40.0)")
    parser.add_argument("--warn-free-gb", type=float, default=None, help="Warning & --apply reclaim watermark GiB (default: profile or 60.0)")
    parser.add_argument("--stale-days", type=float, default=None, help="Minimum age in days for _diag pruning (<1h always protected)")
    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument("--dry-run", action="store_true", help="Safe inspection only without deleting files (default)")
    mode_group.add_argument("--apply", action="store_true", help="Actively run safe reclaim when free space < --warn-free-gb")
    parser.add_argument("--fail-on-warn", action="store_true", help="Exit 2 when overall health status is WARN")
    parser.add_argument("--require-runner-active", action="store_true", help="Escalate inactive/unregistered liveness probe to FAIL (exit 1)")
    parser.add_argument("--list-profiles", action="store_true", help="List all profiles declared in manifest.toml and exit 0")
    parser.add_argument("--json", action="store_true", dest="as_json", help="Emit structured JSON health report to stdout")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    for flag_name, value in (("--min-free-gb", args.min_free_gb), ("--warn-free-gb", args.warn_free_gb), ("--stale-days", args.stale_days)):
        if value is not None and value < 0:
            parser.error(f"{flag_name} must be non-negative")

    manifest = load_manifest(args.manifest)
    if args.list_profiles:
        listing = [
            {
                "profile": name,
                "platform_kind": classify_platform(name, prof),
                "os": prof.get("os"),
                "arch": prof.get("arch"),
                "min_free_disk_gb": prof.get("min_free_disk_gb"),
                "warn_free_disk_gb": prof.get("warn_free_disk_gb"),
            }
            for name, prof in sorted(manifest.get("profiles", {}).items())
            if isinstance(prof, Mapping)
        ]
        if args.as_json:
            print(json.dumps({"profiles": listing}, indent=2, sort_keys=True))
        else:
            for row in listing:
                print(f"{row['profile']:20s} ({row['platform_kind']:16s}) min={row['min_free_disk_gb']}GiB warn={row['warn_free_disk_gb']}GiB")
        return 0

    selected_profile = args.profile or detect_host_profile(manifest)
    try:
        resolve_profile_name(selected_profile, manifest)
    except ValueError as exc:
        parser.error(str(exc))

    exit_code, report = run_health_check(
        manifest,
        selected_profile,
        path=args.path,
        runner_root=args.runner_root,
        work_folder=args.work_folder,
        home_dir=args.home_dir,
        min_free_gb=args.min_free_gb,
        warn_free_gb=args.warn_free_gb,
        stale_days=args.stale_days,
        apply=args.apply,
        fail_on_warn=args.fail_on_warn,
        require_runner_active=args.require_runner_active,
    )
    if args.as_json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(render_human_summary(report), file=(sys.stderr if exit_code == 1 else sys.stdout))
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
