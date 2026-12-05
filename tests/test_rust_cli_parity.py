"""Black-box CLI parity harness comparing the Rust binary against Python CLI.

Exercises M1 commands (`version`, `describe`, `doctor`) and machine-JSON
usage-error envelopes/exit codes so the Rust rewrite stays locked to the
Python contract at every milestone.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_BIN = REPO_ROOT / "target" / "debug" / "agent-session-control"


def _run_py(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-m", "agent_session_control", *args],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def _run_rs(*args: str) -> subprocess.CompletedProcess[str]:
    if not RUST_BIN.exists():
        pytest.skip(f"Rust binary not built at {RUST_BIN}; run `cargo build --bin agent-session-control`.")
    return subprocess.run(
        [str(RUST_BIN), *args],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def test_version_parity() -> None:
    py = _run_py("version", "--json")
    rs = _run_rs("version", "--json")
    assert py.returncode == 0
    assert rs.returncode == 0

    py_env = json.loads(py.stdout)
    rs_env = json.loads(rs.stdout)

    assert py_env["ok"] is True and rs_env["ok"] is True
    assert py_env["error"] is None and rs_env["error"] is None
    assert py_env["meta"] == rs_env["meta"]
    assert py_env["data"]["package"] == rs_env["data"]["package"]
    assert py_env["data"]["version"] == rs_env["data"]["version"]


def test_describe_full_catalog_parity() -> None:
    py = _run_py("describe", "--json")
    rs = _run_rs("describe", "--json")
    assert py.returncode == 0
    assert rs.returncode == 0

    py_env = json.loads(py.stdout)
    rs_env = json.loads(rs.stdout)
    assert py_env == rs_env


@pytest.mark.parametrize("command", ["version", "describe", "doctor", "plan create", "run submit", "acp"])
def test_describe_single_command_parity(command: str) -> None:
    py = _run_py("describe", "--command", command, "--json")
    rs = _run_rs("describe", "--command", command, "--json")
    assert py.returncode == 0
    assert rs.returncode == 0
    assert json.loads(py.stdout) == json.loads(rs.stdout)


def test_describe_unknown_command_error_parity() -> None:
    py = _run_py("describe", "--command", "nonexistent", "--json")
    rs = _run_rs("describe", "--command", "nonexistent", "--json")
    assert py.returncode == 2
    assert rs.returncode == 2
    assert json.loads(py.stdout) == json.loads(rs.stdout)


def test_doctor_runtimes_and_root_parity(tmp_path: Path) -> None:
    isolated_root = tmp_path / "state"
    py = _run_py("doctor", "--root", str(isolated_root), "--json")
    rs = _run_rs("doctor", "--root", str(isolated_root), "--json")
    assert py.returncode == 0
    assert rs.returncode == 0

    py_env = json.loads(py.stdout)
    rs_env = json.loads(rs.stdout)

    assert py_env["ok"] is True and rs_env["ok"] is True
    assert py_env["meta"] == rs_env["meta"]
    assert py_env["data"]["package"] == rs_env["data"]["package"]
    assert py_env["data"]["runtimes"] == rs_env["data"]["runtimes"]
    assert py_env["data"]["root"] == rs_env["data"]["root"]
    assert rs_env["data"]["extras"]["history"] == "installed"
    assert not isolated_root.exists(), "doctor must stay strictly read-only"


def test_usage_error_envelope_parity() -> None:
    py = _run_py("unknown-subcommand")
    rs = _run_rs("unknown-subcommand")
    assert py.returncode == 2
    assert rs.returncode == 2

    py_env = json.loads(py.stdout)
    rs_env = json.loads(rs.stdout)
    assert py_env["ok"] is False and rs_env["ok"] is False
    assert py_env["data"] is None and rs_env["data"] is None
    assert py_env["error"]["code"] == "usage_error"
    assert rs_env["error"]["code"] == "usage_error"
    assert py_env["meta"] == rs_env["meta"]
    assert rs_env["error"]["hint"]
    assert rs_env["error"]["next_commands"]


def test_acp_usage_error_keeps_stdout_clean() -> None:
    py = _run_py("acp")
    rs = _run_rs("acp")
    assert py.returncode == 2
    assert rs.returncode == 2
    assert py.stdout == ""
    assert rs.stdout == ""
