"""Client managing a loopback rustata-cli serve subprocess over JSON-RPC."""

from __future__ import annotations

import atexit
import itertools
import json
import os
import secrets
import shutil
import subprocess
import tempfile
import threading
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any


class RustataClientError(RuntimeError):
    """Raised when the rustata-cli serve process or RPC transport fails."""


def find_rustata_cli(explicit: str | None = None) -> str:
    """Locate the rustata-cli binary from explicit arg, RUSTATA_CLI env, or PATH."""
    candidates: list[str] = []
    if explicit:
        candidates.append(explicit)
    env_path = os.environ.get("RUSTATA_CLI")
    if env_path:
        candidates.append(env_path)
    for name in ("rustata-cli", "rustata"):
        found = shutil.which(name)
        if found:
            candidates.append(found)
    # Package-local bin/ fallback for prototype setups
    pkg_bin = Path(__file__).resolve().parent.parent / "bin" / "rustata-cli"
    if pkg_bin.is_file():
        candidates.append(str(pkg_bin))

    for candidate in candidates:
        p = Path(candidate).expanduser()
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)

    raise RustataClientError(
        "Could not find executable 'rustata-cli'. Set the RUSTATA_CLI environment "
        "variable or put rustata-cli on PATH."
    )


class RustataClient:
    """Manages one persistent rustata-cli serve session bound to 127.0.0.1."""

    def __init__(
        self,
        cli_path: str | None = None,
        workspace_root: str | None = None,
        startup_timeout: float = 15.0,
    ) -> None:
        self.cli_path = find_rustata_cli(cli_path)
        self.workspace_root = os.path.abspath(workspace_root or os.getcwd())
        self.startup_timeout = startup_timeout

        self._proc: subprocess.Popen[str] | None = None
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._stderr_lines: list[str] = []
        self._stderr_thread: threading.Thread | None = None
        self._base_url: str | None = None
        self._token: str | None = None
        self._id_counter = itertools.count(1)
        self._lock = threading.Lock()
        self._atexit_registered = False

    @property
    def is_running(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    @property
    def base_url(self) -> str:
        if not self._base_url:
            raise RustataClientError("rustata-cli serve is not started")
        return self._base_url

    def start(self) -> dict[str, Any]:
        """Start rustata-cli serve bound to 127.0.0.1:0 with a per-session bearer token."""
        if self.is_running:
            return {"url": self._base_url}

        self._tmpdir = tempfile.TemporaryDirectory(prefix="rustata-kernel-")
        tmp = Path(self._tmpdir.name)

        # Minimal assets dir containing index.html (serve.rs requires index.html at startup).
        assets_dir = tmp / "assets"
        assets_dir.mkdir(mode=0o700)
        (assets_dir / "index.html").write_text(
            "<!doctype html><title>Rustata Kernel</title>", encoding="utf-8"
        )

        # 32-byte random bearer token written with 0600 permissions so it is never on argv.
        token = secrets.token_hex(32)
        token_file = tmp / "token"
        fd = os.open(str(token_file), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            os.write(fd, (token + "\n").encode("ascii"))
        finally:
            os.close(fd)

        env = os.environ.copy()
        env.setdefault("RUSTATA_TELEMETRY", "0")

        cmd = [
            self.cli_path,
            "--json",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--token-file",
            str(token_file),
            "--assets-dir",
            str(assets_dir),
            "--workspace-root",
            self.workspace_root,
        ]

        self._stderr_lines = []
        self._proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )

        if not self._atexit_registered:
            atexit.register(self.stop)
            self._atexit_registered = True

        # Drain stderr in background so the child never blocks on a full pipe.
        def _drain_stderr(stream: Any) -> None:
            try:
                for line in stream:
                    self._stderr_lines.append(line.rstrip("\n"))
                    if len(self._stderr_lines) > 200:
                        self._stderr_lines.pop(0)
            except Exception:
                pass

        self._stderr_thread = threading.Thread(
            target=_drain_stderr, args=(self._proc.stderr,), daemon=True
        )
        self._stderr_thread.start()

        # Read the single JSON startup announcement line from stdout.
        line_box: list[str] = []

        def _read_first_line() -> None:
            assert self._proc is not None and self._proc.stdout is not None
            line_box.append(self._proc.stdout.readline())

        reader = threading.Thread(target=_read_first_line, daemon=True)
        reader.start()
        reader.join(timeout=self.startup_timeout)

        if reader.is_alive():
            self.stop()
            raise RustataClientError(
                f"Timed out after {self.startup_timeout}s waiting for rustata-cli serve to start"
            )

        raw_line = line_box[0].strip() if line_box else ""
        if not raw_line:
            stderr_tail = "\n".join(self._stderr_lines[-20:])
            code = self._proc.poll()
            self.stop()
            raise RustataClientError(
                f"rustata-cli serve exited before announcing URL (code={code}). "
                f"Stderr: {stderr_tail}"
            )

        try:
            announcement = json.loads(raw_line)
        except json.JSONDecodeError as exc:
            self.stop()
            raise RustataClientError(
                f"Unexpected startup line from rustata-cli serve: {raw_line!r}"
            ) from exc

        if announcement.get("rc") != 0:
            self.stop()
            raise RustataClientError(
                f"rustata-cli serve failed to start: {announcement}"
            )

        payload = announcement.get("payload") or {}
        url = payload.get("url")
        if not url:
            self.stop()
            raise RustataClientError(
                f"rustata-cli serve announcement missing payload.url: {announcement}"
            )

        self._base_url = url.rstrip("/")
        self._token = token
        return payload

    def stop(self) -> None:
        """Terminate rustata-cli serve and clean up temporary credential files."""
        proc = self._proc
        self._proc = None
        self._base_url = None
        self._token = None

        if proc is not None and proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                try:
                    proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
            except Exception:
                pass

        if self._tmpdir is not None:
            try:
                self._tmpdir.cleanup()
            except Exception:
                pass
            self._tmpdir = None

    def restart(self) -> dict[str, Any]:
        """Stop the current session and launch a fresh rustata-cli serve process."""
        self.stop()
        return self.start()

    def rpc(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        timeout: float | None = None,
    ) -> Any:
        """Send one JSON-RPC 2.0 request to POST /api/rpc with bearer authentication."""
        if not self.is_running:
            self.start()

        req_id = next(self._id_counter)
        payload: dict[str, Any] = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
        }
        if params is not None:
            payload["params"] = params

        body = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            f"{self._base_url}/api/rpc",
            data=body,
            method="POST",
            headers={
                "Authorization": f"Bearer {self._token}",
                "Content-Type": "application/json",
                "Accept": "application/json",
            },
        )

        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8")
        except urllib.error.HTTPError as exc:
            err_body = exc.read().decode("utf-8", errors="replace")
            raise RustataClientError(
                f"HTTP {exc.code} from rustata-cli serve on {method}: {err_body}"
            ) from exc
        except urllib.error.URLError as exc:
            raise RustataClientError(
                f"Cannot reach rustata-cli serve on {method}: {exc}"
            ) from exc

        data = json.loads(raw)
        if "error" in data and data["error"] is not None:
            err = data["error"]
            raise RustataClientError(
                f"RPC error on {method} (code={err.get('code')}): {err.get('message')}"
            )
        return data.get("result")

    def eval(self, code: str) -> dict[str, Any]:
        """Evaluate Stata code in the persistent session."""
        return self.rpc("session.eval", {"code": code})

    def get_plot(self, plot_id: str) -> dict[str, Any]:
        """Fetch a PlotSpec (including standalone SVG when available) by plot ID."""
        res = self.rpc("plots.get", {"id": plot_id})
        return res.get("plot", {}) if isinstance(res, dict) else {}

    def cancel(self) -> Any:
        """Interrupt a running session.eval out of band."""
        if not self.is_running:
            return None
        return self.rpc("session.cancel", {}, timeout=5.0)

    def info(self) -> dict[str, Any]:
        """Return session metadata out of band."""
        return self.rpc("session.info", {}, timeout=5.0)
