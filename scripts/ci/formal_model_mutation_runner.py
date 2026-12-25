"""The single TLC runner and semantic oracle shared by model mutation families."""

from __future__ import annotations

import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[2]
EX_TEMPFAIL = 75
EX_TIMEOUT = 124
DEFAULT_ADMISSION_RETRIES = 4
DEFAULT_ADMISSION_BACKOFF_SECONDS = 5.0
MAX_ADMISSION_BACKOFF_SECONDS = 60.0

_TLC_EXECUTION_MARKERS = (
    "TLC2 Version",
    "Model checking completed.",
    "Error: Invariant ",
    "Temporal properties were violated.",
    "Action property ",
    "Finished computing initial states",
)
_PRESSURE_QUALIFIERS = ("refused", "psi", "pressure", "unavailable", "busy")
_PSI_MARKERS = ("io psi", "memory psi", "cpu psi")
_PSI_QUALIFIERS = ("refused", "pressure", "exceeded", "threshold", "unavailable")


def _tlc_executed(output: str) -> bool:
    if any(marker in output for marker in _TLC_EXECUTION_MARKERS):
        return True
    return "Invariant " in output and " is violated" in output


def is_admission_refusal(returncode: int, output: str) -> bool:
    """Return True when a TLC launch was refused by host admission/pressure.

    Exit 75 (EX_TEMPFAIL) is the host admission/resource-unavailable contract
    and is never a valid TLC semantic verdict. For other nonzero exits, require
    explicit host-admission / PSI refusal markers while confirming TLC itself
    never executed, so genuine TLC errors or invariant kills are never retried
    or misclassified.
    """
    if returncode == EX_TEMPFAIL:
        return True
    if returncode == 0 or _tlc_executed(output):
        return False
    lower = output.lower()
    if "resource-unavailable" in lower:
        return True
    if ("cargo admission:" in lower or "awaken-build-admission" in lower) and any(
        token in lower for token in _PRESSURE_QUALIFIERS
    ):
        return True
    if any(marker in lower for marker in _PSI_MARKERS) and any(
        token in lower for token in _PSI_QUALIFIERS
    ):
        return True
    return False


def _resolve_retry_count(explicit: int | None) -> int:
    if explicit is not None:
        if explicit < 0:
            raise ValueError(f"admission_retries must be >= 0, got {explicit}")
        return explicit
    raw = os.environ.get("AWAKEN_TLC_ADMISSION_RETRIES")
    if raw is None or not raw.strip():
        return DEFAULT_ADMISSION_RETRIES
    value = int(raw.strip())
    if value < 0:
        raise ValueError(f"AWAKEN_TLC_ADMISSION_RETRIES must be >= 0, got {value}")
    return value


def _resolve_backoff_seconds(explicit: float | None) -> float:
    if explicit is not None:
        if explicit < 0:
            raise ValueError(f"admission_backoff_seconds must be >= 0, got {explicit}")
        return float(explicit)
    raw = os.environ.get("AWAKEN_TLC_ADMISSION_BACKOFF_SECONDS")
    if raw is None or not raw.strip():
        return DEFAULT_ADMISSION_BACKOFF_SECONDS
    value = float(raw.strip())
    if value < 0:
        raise ValueError(f"AWAKEN_TLC_ADMISSION_BACKOFF_SECONDS must be >= 0, got {value}")
    return value


def _uses_phase_admission_wrapper() -> bool:
    """Return True when PATH's java adapter acquires host admission via deadline.py.

    In that mode, passing the case timeout through AWAKEN_JAVA_POST_ADMIT_TIMEOUT_SECONDS
    ensures the execution timer starts only AFTER host admission is granted, so
    waiting in the host admission queue can never exhaust the per-case TLC timeout.
    """
    return (
        os.environ.get("AWAKEN_JAVA_ADMISSION_WRAPPER") == "1"
        and os.environ.get("AWAKEN_CARGO_ADMITTED") != "1"
    )


def _run_tlc_with_admission_retry(
    command: list[str],
    *,
    cwd: Path,
    timeout_seconds: int,
    case_label: str,
    max_retries: int,
    base_backoff_seconds: float,
) -> subprocess.CompletedProcess[str]:
    attempts = max_retries + 1
    defer_timeout = _uses_phase_admission_wrapper()
    run_kwargs: dict[str, object] = {
        "cwd": cwd,
        "text": True,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.STDOUT,
        "check": False,
    }
    if defer_timeout:
        env = dict(os.environ)
        env["AWAKEN_JAVA_POST_ADMIT_TIMEOUT_SECONDS"] = str(timeout_seconds)
        run_kwargs["env"] = env
        run_kwargs["timeout"] = None
    else:
        run_kwargs["timeout"] = timeout_seconds

    for attempt in range(attempts):
        # Timeouts escape immediately as TimeoutExpired, never retried into a fake kill.
        result = subprocess.run(command, **run_kwargs)
        stdout = result.stdout or ""
        if defer_timeout and result.returncode == EX_TIMEOUT:
            raise subprocess.TimeoutExpired(command, timeout_seconds, output=stdout)
        if not is_admission_refusal(result.returncode, stdout):
            return result
        if attempt < max_retries:
            shutil.rmtree(cwd / "states", ignore_errors=True)
            base_delay = min(MAX_ADMISSION_BACKOFF_SECONDS, base_backoff_seconds * (2 ** attempt))
            jitter = random.uniform(0.0, min(1.0, base_delay * 0.25)) if base_delay > 0 else 0.0
            delay = min(MAX_ADMISSION_BACKOFF_SECONDS, base_delay + jitter)
            print(
                f"{case_label}: transient host admission refusal (exit={result.returncode}), "
                f"retrying in {delay:.1f}s (attempt {attempt + 1}/{attempts})",
                file=sys.stderr,
            )
            time.sleep(delay)
        else:
            print(
                f"{case_label} blocked by transient host admission refusal after {attempts} attempts "
                f"(exit={result.returncode}):\n{stdout}",
                file=sys.stderr,
            )
            raise SystemExit(EX_TEMPFAIL)
    raise AssertionError("unreachable")


def check_tlc_model_mutations(tlc_jar: Path, name: str, source: str, config: str,
                              mutations: list[tuple[str, str, str]], *,
                              dependencies: tuple[str, ...] = (),
                              heap_mb: int = 512, timeout_seconds: int = 180,
                              workers: int = 1,
                              admission_retries: int | None = None,
                              admission_backoff_seconds: float | None = None) -> None:
    # One TLC invocation/oracle for every model mutation family. Validate both
    # the process result and semantic outcome; always establish the green base.
    max_retries = _resolve_retry_count(admission_retries)
    base_backoff = _resolve_backoff_seconds(admission_backoff_seconds)
    cases = [(source, config, None), *mutations]
    for model_text, config_text, invariant in cases:
        case_label = f"{name} {'baseline' if invariant is None else f'mutant for {invariant}'}"
        with tempfile.TemporaryDirectory(prefix="awaken-tlc-mutant-") as temp:
            directory = Path(temp)
            for dependency in dependencies:
                shutil.copy2(ROOT / f"formal/tla/{dependency}.tla", directory)
            model = directory / f"{name}.tla"
            model.write_text(model_text, encoding="utf-8")
            config_path = directory / f"{name}.cfg"
            config_path.write_text(config_text, encoding="utf-8")
            # Pinned TLC extracts standard modules by name and deletes them on
            # JVM exit. -metadir isolates states, not those parser files; reuse
            # this invocation's owner for JVM temporaries as well. A timeout or
            # missing tool escapes as an error, never as a semantic kill.
            command = ["java", f"-Djava.io.tmpdir={directory}", f"-Xmx{heap_mb}m", "-XX:+UseParallelGC", "-jar", str(tlc_jar.resolve()),
                       "-workers", str(workers), "-metadir", str(directory / "states"), "-config", str(config_path), str(model)]
            result = _run_tlc_with_admission_retry(
                command,
                cwd=directory,
                timeout_seconds=timeout_seconds,
                case_label=case_label,
                max_retries=max_retries,
                base_backoff_seconds=base_backoff,
            )
            temporal = invariant is not None and invariant.startswith("temporal:")
            action = invariant is not None and invariant.startswith("action:")
            if temporal:
                # TLC does not name a failed temporal property in its output.
                # Restrict this oracle to one explicitly named CFG property.
                properties = [line.strip() for line in config_text.splitlines()
                              if line.strip().startswith(("PROPERTY ", "PROPERTIES "))]
                if properties != [f"PROPERTIES {invariant.removeprefix('temporal:')}"]:
                    raise SystemExit("temporal mutation requires one exact named property")
            expected_code = 0 if invariant is None else (13 if temporal or action else 12)
            expected_text = ("Model checking completed. No error has been found." if invariant is None
                             else f"Action property {invariant.removeprefix('action:')} is violated." if action
                             else "Temporal properties were violated." if temporal
                             else f"Invariant {invariant} is violated")
            if result.returncode != expected_code or expected_text not in result.stdout:
                raise SystemExit(f"{name} {'baseline failed' if invariant is None else f'mutant for {invariant} was not killed correctly'} (exit={result.returncode}):\n{result.stdout}")
