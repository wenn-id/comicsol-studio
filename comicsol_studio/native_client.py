"""Subprocess client for the native ``comic-sol`` Rust+Blood engine.

Provides two bounded entry points to the pinned native binary:

1. ``NativeClient`` — one persistent ``comic-sol studio --root <data_root>``
   NDJSON gateway process per Studio data root, spawned lazily on first call.
   Binary payloads move through the gateway-pinned ``staging/`` and
   ``project-exports/`` directories using opaque flat filenames.
2. ``run_cli`` — bounded one-shot ``comic-sol --json ...`` invocations for CLI
   operations not exposed as NDJSON gateway ops (``validate``, ``bind-plan``,
   ``resume``, ``skill ...``).

Lifecycle & transport guarantees:
- Lazy subprocess spawn: database/auth-only code paths never start the engine.
- Clean teardown: live clients register in a ``WeakSet`` closed via ``atexit``
  before interpreter finalization; ``_terminate`` joins the reader thread
  before closing ``stdout`` and skips ``stdout.close()`` during
  ``sys.is_finalizing()`` so CPython never aborts with ``_enter_buffered_busy``.
- Framing resilience: an oversized response, malformed JSON/envelope, or
  response ID mismatch immediately invalidates and terminates the broken child
  and discards its reader queue so the next independent request starts clean
  without silently replaying an unknown-outcome mutation.
"""

from __future__ import annotations

import atexit
import json
import os
import queue
import secrets
import shutil
import subprocess
import sys
import threading
import weakref
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

MAX_FRAME_BYTES = 2 * 1024 * 1024
DEFAULT_REQUEST_TIMEOUT = 300.0
DEFAULT_CLI_TIMEOUT = 120.0

_LIVE_CLIENTS: weakref.WeakSet[NativeClient] = weakref.WeakSet()
_LIVE_CLIENTS_LOCK = threading.Lock()
_PROBED_BINARIES: set[Path] = set()
_PROBED_LOCK = threading.Lock()
_ROOT_CLIENTS: dict[Path, NativeClient] = {}
_ROOT_CLIENTS_LOCK = threading.Lock()


def _close_live_clients() -> None:
    """Close open gateway processes before interpreter finalization freezes daemon threads."""
    with _ROOT_CLIENTS_LOCK:
        _ROOT_CLIENTS.clear()
    with _LIVE_CLIENTS_LOCK:
        clients = list(_LIVE_CLIENTS)
    for client in clients:
        try:
            client.close()
        except Exception:
            pass


atexit.register(_close_live_clients)


class NativeGatewayError(ValueError):
    """The native ``comic-sol`` engine returned a structured error envelope."""

    def __init__(self, envelope: Mapping[str, Any]) -> None:
        error = envelope.get("error")
        self.envelope = dict(envelope)
        self.error = dict(error) if isinstance(error, Mapping) else {}
        self.code = str(self.error.get("code") or "CS-GEN-001")
        self.category = str(self.error.get("category") or "unexpected")
        self.message = str(self.error.get("message") or "native engine error")
        self.reason = self.error.get("reason")
        self.recovery = self.error.get("recovery")
        issues = self.error.get("issues")
        if isinstance(issues, list):
            self.issues: tuple[str, ...] = tuple(str(item) for item in issues)
        else:
            self.issues = ()
        super().__init__(self.message)


class NativeUnavailableError(NativeGatewayError):
    """The native engine binary is unavailable or the gateway child died/timed out."""

    def __init__(self, message: str) -> None:
        super().__init__(
            {
                "error": {
                    "code": "CS-GEN-001",
                    "category": "unexpected",
                    "message": message,
                }
            }
        )


class HandoffResultError(NativeGatewayError):
    """Canonical handoff rejected a result raster or receipt (CS-HANDOFF-003)."""


class InputResourceLimitError(NativeGatewayError):
    """Input or response exceeded a canonical resource limit (CS-SEC-002)."""


def _envelope_exception(envelope: Mapping[str, Any]) -> NativeGatewayError:
    error = envelope.get("error")
    code = error.get("code") if isinstance(error, Mapping) else None
    if code == "CS-HANDOFF-003":
        return HandoffResultError(envelope)
    if code == "CS-SEC-002":
        return InputResourceLimitError(envelope)
    return NativeGatewayError(envelope)


def resolve_binary() -> Path:
    """Locate the native ``comic-sol`` binary, failing closed when it is absent."""
    configured = os.environ.get("COMIC_SOL_BIN", "").strip()
    if configured:
        candidate = Path(configured).expanduser()
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
        raise NativeUnavailableError(
            "COMIC_SOL_BIN does not point to an executable native comic-sol binary"
        )
    found = shutil.which("comic-sol")
    if found:
        candidate = Path(found)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate.resolve()
    raise NativeUnavailableError(
        "native comic-sol binary is unavailable; set COMIC_SOL_BIN or install comic-sol on PATH"
    )


def probe_binary(binary: Path) -> None:
    """Fail closed unless ``binary --version`` reports a Comic Sol build."""
    resolved = binary.resolve()
    with _PROBED_LOCK:
        if resolved in _PROBED_BINARIES:
            return
    try:
        output = subprocess.run(
            [str(resolved), "--version"],
            check=False,
            capture_output=True,
            timeout=15,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise NativeUnavailableError("native comic-sol binary failed its version probe") from error
    if output.returncode != 0 or not output.stdout.startswith(b"comic-sol "):
        raise NativeUnavailableError("native comic-sol binary failed its version probe")
    with _PROBED_LOCK:
        _PROBED_BINARIES.add(resolved)


def run_cli(
    args: Sequence[str],
    *,
    timeout: float = DEFAULT_CLI_TIMEOUT,
    allow_error_envelope: bool = False,
) -> dict[str, Any]:
    """Execute one ``comic-sol --json ...`` command and return its parsed JSON envelope."""
    binary = resolve_binary()
    probe_binary(binary)
    try:
        completed = subprocess.run(
            [str(binary), "--json", *args],
            check=False,
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        raise TimeoutError("native comic-sol command timed out") from error
    except OSError as error:
        raise NativeUnavailableError("native comic-sol command could not be started") from error
    try:
        envelope = json.loads(completed.stdout)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        detail = completed.stderr.strip()[:400]
        raise NativeUnavailableError(
            f"native comic-sol returned no JSON envelope: {detail}"
        ) from error
    if not isinstance(envelope, dict):
        raise NativeUnavailableError("native comic-sol returned a malformed envelope")
    if envelope.get("ok") is True or allow_error_envelope:
        return envelope
    error_obj = envelope.get("error")
    if isinstance(error_obj, Mapping) and error_obj.get("code") == "CS-LOCK-001":
        raise TimeoutError(str(error_obj.get("message") or "project is locked"))
    raise _envelope_exception(envelope)


class NativeClient:
    """One pinned ``comic-sol studio --root`` process with serialized NDJSON I/O."""

    def __init__(self, binary: Path, data_root: Path) -> None:
        self.binary = binary.resolve()
        self.data_root = data_root.resolve()
        self._lock = threading.Lock()
        self._next_id = 0
        self._process: subprocess.Popen[bytes] | None = None
        self._lines: queue.Queue[bytes | None] = queue.Queue()
        self._reader: threading.Thread | None = None
        with _LIVE_CLIENTS_LOCK:
            _LIVE_CLIENTS.add(self)

    def _spawn(self) -> None:
        self.data_root.mkdir(parents=True, exist_ok=True)
        process = subprocess.Popen(
            [str(self.binary), "studio", "--root", str(self.data_root)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self._process = process
        lines: queue.Queue[bytes | None] = queue.Queue()
        self._lines = lines
        stdout = process.stdout
        assert stdout is not None

        def pump() -> None:
            try:
                while True:
                    line = stdout.readline(MAX_FRAME_BYTES + 2)
                    if not line:
                        break
                    lines.put(line)
            except (OSError, ValueError):
                pass
            finally:
                lines.put(None)

        self._reader = threading.Thread(target=pump, daemon=True)
        self._reader.start()

    def _terminate(
        self,
        process: subprocess.Popen[bytes] | None,
        reader: threading.Thread | None = None,
    ) -> None:
        if process is None:
            return
        try:
            if process.stdin is not None:
                process.stdin.close()
        except OSError:
            pass
        try:
            process.wait(timeout=10)
        except subprocess.SubprocessError:
            try:
                process.kill()
            except OSError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.SubprocessError:
                pass
        # During interpreter finalization, daemon reader threads may still hold
        # the BufferedReader lock on process.stdout; closing stdout there triggers
        # CPython's fatal _enter_buffered_busy abort.
        if sys.is_finalizing():
            return
        if reader is not None and reader is not threading.current_thread():
            reader.join(timeout=2.0)
        if reader is None or not reader.is_alive():
            try:
                if process.stdout is not None:
                    process.stdout.close()
            except (OSError, ValueError):
                pass

    def _discard_transport(self) -> None:
        """Invalidate a broken/desynchronized transport without spawning a replacement yet."""
        process, self._process = self._process, None
        reader, self._reader = self._reader, None
        self._lines = queue.Queue()
        self._terminate(process, reader)

    def _restart(self) -> None:
        self._discard_transport()
        self._spawn()

    def call(
        self,
        op: str,
        params: Mapping[str, Any] | None = None,
        *,
        timeout: float = DEFAULT_REQUEST_TIMEOUT,
        retry_on_eof: bool = True,
    ) -> Any:
        """Execute one gateway operation and return its ``data`` payload."""
        with self._lock:
            self._next_id += 1
            request_id = self._next_id
            frame = json.dumps(
                {"id": request_id, "op": op, "params": dict(params or {})},
                separators=(",", ":"),
            ).encode("utf-8")
            if len(frame) > MAX_FRAME_BYTES:
                raise InputResourceLimitError(
                    {
                        "error": {
                            "code": "CS-SEC-002",
                            "category": "resource-limit",
                            "message": "the Studio JSON frame limit",
                        }
                    }
                )
            if self._process is None:
                self._spawn()
            attempts = (0, 1) if retry_on_eof else (0,)
            for attempt in attempts:
                try:
                    return self._round_trip(frame, request_id, timeout)
                except NativeUnavailableError:
                    if attempt == attempts[-1]:
                        self._discard_transport()
                        raise
                    self._restart()
            raise AssertionError("unreachable")

    def _round_trip(self, frame: bytes, request_id: int, timeout: float) -> Any:
        process = self._process
        stdin = process.stdin if process is not None else None
        if stdin is None:
            raise NativeUnavailableError("native gateway process is unavailable")
        try:
            stdin.write(frame + b"\n")
            stdin.flush()
        except (BrokenPipeError, OSError) as error:
            raise NativeUnavailableError("native gateway process is unavailable") from error
        try:
            line = self._lines.get(timeout=timeout)
        except queue.Empty as error:
            self._discard_transport()
            raise TimeoutError("native gateway request timed out") from error
        if line is None:
            raise NativeUnavailableError("native gateway process closed its output")
        if len(line) > MAX_FRAME_BYTES + 1 or (
            len(line) == MAX_FRAME_BYTES + 1 and not line.endswith(b"\n")
        ):
            # An oversized line splits across multiple readline() chunks; discard
            # the broken child and its reader queue so subsequent calls never see
            # trailing bytes or mismatched response IDs.
            self._discard_transport()
            raise InputResourceLimitError(
                {
                    "error": {
                        "code": "CS-SEC-002",
                        "category": "resource-limit",
                        "message": "the Studio JSON frame limit",
                    }
                }
            )
        if not line.endswith(b"\n"):
            self._discard_transport()
            raise NativeGatewayError(
                {
                    "error": {
                        "code": "CS-GEN-001",
                        "category": "unexpected",
                        "message": "native gateway returned a truncated frame",
                    }
                }
            )
        try:
            envelope = json.loads(line)
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            self._discard_transport()
            raise NativeGatewayError(
                {
                    "error": {
                        "code": "CS-GEN-001",
                        "category": "unexpected",
                        "message": "native gateway returned a malformed frame",
                    }
                }
            ) from error
        if not isinstance(envelope, dict) or "ok" not in envelope:
            self._discard_transport()
            raise NativeGatewayError(
                {
                    "error": {
                        "code": "CS-GEN-001",
                        "category": "unexpected",
                        "message": "native gateway returned a malformed envelope",
                    }
                }
            )
        if envelope.get("id") != request_id:
            self._discard_transport()
            raise NativeGatewayError(
                {
                    "error": {
                        "code": "CS-GEN-001",
                        "category": "unexpected",
                        "message": "native gateway response id mismatch",
                    }
                }
            )
        if envelope.get("ok") is True:
            return envelope.get("data")
        error_obj = envelope.get("error")
        if isinstance(error_obj, Mapping) and error_obj.get("code") == "CS-LOCK-001":
            raise TimeoutError(str(error_obj.get("message") or "project is locked"))
        raise _envelope_exception(envelope)

    def staging_name(self, suffix: str = "") -> str:
        """Mint one opaque flat filename inside the pinned staging root."""
        return f"studio-{secrets.token_hex(16)}{suffix}"

    def close(self) -> None:
        self._discard_transport()

    def __del__(self) -> None:
        try:
            process = getattr(self, "_process", None)
            reader = getattr(self, "_reader", None)
            self._process = None
            self._reader = None
        except Exception:
            return
        if process is not None:
            try:
                self._terminate(process, reader)
            except Exception:
                pass

    def __enter__(self) -> NativeClient:
        return self

    def __exit__(self, *args: object) -> None:
        self.close()


def client_for(data_root: Path) -> NativeClient:
    """Return the persistent ``NativeClient`` pinned to ``data_root``."""
    resolved = data_root.resolve()
    with _ROOT_CLIENTS_LOCK:
        existing = _ROOT_CLIENTS.get(resolved)
        if existing is not None:
            return existing
        binary = resolve_binary()
        probe_binary(binary)
        client = NativeClient(binary, resolved)
        _ROOT_CLIENTS[resolved] = client
        return client


def close_data_root(data_root: Path) -> None:
    """Close and evict the persistent ``NativeClient`` bound to ``data_root``."""
    resolved = data_root.resolve()
    with _ROOT_CLIENTS_LOCK:
        client = _ROOT_CLIENTS.pop(resolved, None)
    if client is not None:
        client.close()
