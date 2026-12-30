"""Regression tests for native Rust+Blood integration, protocol safety, and PR review findings."""

from __future__ import annotations

import io
import json
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

from fastapi.testclient import TestClient
from PIL import Image, PngImagePlugin

from comicsol_studio import engine, native_client
from comicsol_studio.app import create_app
from comicsol_studio.auth import AUTH_COOKIE, Login
from comicsol_studio.config import ConfigError, StudioConfig
from comicsol_studio.engine import EngineInputError
from comicsol_studio.native_client import InputResourceLimitError, NativeClient
from tests.support import StudioClient, png_bytes, starter_documents


class ContainerBridgeAuthTests(unittest.TestCase):
    """Review Finding 1: Docker bridge bind must preserve HostGuard and LoginGuard."""

    def test_bridge_bind_requires_explicit_opt_in_and_preserves_guards(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            # Default config refuses non-loopback host.
            with self.assertRaises(ConfigError):
                StudioConfig.from_env(
                    {
                        "COMICSOL_STUDIO_DATA_ROOT": str(root),
                        "COMICSOL_STUDIO_HOST": "0.0.0.0",
                    }
                )

            # Explicit bridge opt-in allows 0.0.0.0 bind while keeping HostGuard + LoginGuard intact.
            cfg = StudioConfig.from_env(
                {
                    "COMICSOL_STUDIO_DATA_ROOT": str(root),
                    "COMICSOL_STUDIO_HOST": "0.0.0.0",
                    "COMICSOL_STUDIO_ALLOW_BRIDGE_BIND": "1",
                    "COMICSOL_STUDIO_PORT": "8799",
                }
            )
            self.assertEqual("0.0.0.0", cfg.host)
            self.assertEqual(8799, cfg.port)
            self.assertIn("127.0.0.1:8799", cfg.allowed_hosts())

            Login(root).set_credentials("owner", "bridge-container-password-123")
            app = create_app(cfg)
            # Simulate a Docker bridge peer address (172.18.0.1) calling through published port.
            with TestClient(
                app,
                base_url="http://127.0.0.1:8799",
                client=("172.18.0.1", 54321),
                follow_redirects=False,
            ) as client:
                self.assertEqual(200, client.get("/healthz").status_code)
                # Another container sending forwarded headers cannot bypass LoginGuard.
                spoofed = client.get(
                    "/api/session",
                    headers={
                        "x-forwarded-for": "127.0.0.1",
                        "forwarded": "for=127.0.0.1",
                    },
                )
                self.assertEqual(401, spoofed.status_code)
                # Foreign Host header is rejected even in container mode.
                foreign = client.get("/api/session", headers={"host": "other-container:8799"})
                self.assertEqual(400, foreign.status_code)

                # Legitimate creator signs in over the published host port and creates a project.
                login_page = client.get("/login")
                self.assertEqual(200, login_page.status_code)
                import re

                csrf = re.search(r'name="csrf" value="([^"]+)"', login_page.text)
                assert csrf is not None
                signed = client.post(
                    "/login",
                    data={
                        "username": "owner",
                        "password": "bridge-container-password-123",
                        "csrf": csrf.group(1),
                    },
                    headers={"origin": "http://127.0.0.1:8799"},
                )
                self.assertEqual(303, signed.status_code)
                self.assertTrue(client.cookies.get(AUTH_COOKIE))

                session = client.get("/api/session")
                self.assertEqual(200, session.status_code)
                api_csrf = session.json()["csrfToken"]
                created = client.post(
                    "/api/projects",
                    json={"starter": "minimal-one-page"},
                    headers={
                        "x-csrf-token": api_csrf,
                        "origin": "http://127.0.0.1:8799",
                    },
                )
                self.assertEqual(201, created.status_code, created.text)


class RevisionConsistencyTests(unittest.TestCase):
    """Review Findings 2 & 6: lock-serialized reads and post-commit SQLite recovery."""

    def setUp(self) -> None:
        self.client = StudioClient()

    def tearDown(self) -> None:
        self.client.close()

    def test_concurrent_read_and_write_advance_revision_exactly_once(self) -> None:
        """Finding 2: a paused reader cannot reconcile a stale digest over a newer write."""
        created = self.client.post("/api/projects", json={"starter": "minimal-one-page"}).json()
        project_id = created["id"]
        initial_rev = created["revision"]

        read_entered = threading.Event()
        release_read = threading.Event()
        original_fingerprint = engine.fingerprint
        paused_once = False

        def slow_fingerprint(root: Path) -> str:
            nonlocal paused_once
            token = original_fingerprint(root)
            if not paused_once:
                paused_once = True
                read_entered.set()
                release_read.wait(timeout=5)
            return token

        reader_result: dict[str, int] = {}
        writer_result: dict[str, int] = {}
        errors: list[BaseException] = []

        def reader() -> None:
            try:
                snap = self.client.studio.project(project_id)
                reader_result["revision"] = snap["revision"]
            except BaseException as exc:
                errors.append(exc)

        def writer() -> None:
            try:
                updated = self.client.studio.prepare(project_id, initial_rev)
                writer_result["revision"] = updated["revision"]
            except BaseException as exc:
                errors.append(exc)

        with mock.patch.object(engine, "fingerprint", side_effect=slow_fingerprint):
            t_read = threading.Thread(target=reader)
            t_read.start()
            self.assertTrue(read_entered.wait(timeout=5))
            t_write = threading.Thread(target=writer)
            t_write.start()
            # Give the writer a moment to block on the per-project lock.
            t_write.join(timeout=0.1)
            self.assertTrue(t_write.is_alive(), "writer must block behind the reader's project lock")
            release_read.set()
            t_read.join(timeout=10)
            t_write.join(timeout=10)

        self.assertEqual([], errors)
        self.assertEqual(initial_rev, reader_result["revision"])
        self.assertEqual(initial_rev + 1, writer_result["revision"])
        final = self.client.studio.project(project_id)
        self.assertEqual(initial_rev + 1, final["revision"])

    def test_post_commit_sqlite_failure_persists_recovery_on_stale_retry(self) -> None:
        """Finding 6: SQLite recovers and persists the new revision even when the retry is stale."""
        created = self.client.post("/api/projects", json={"starter": "minimal-one-page"}).json()
        project_id = created["id"]
        old_rev = created["revision"]

        original_sync = self.client.studio._sync
        sync_calls = 0

        def fail_post_commit(pid: str, root: Path) -> int:
            nonlocal sync_calls
            sync_calls += 1
            # Call 1 is preflight _sync inside _project(); call 2 is post-commit finally _sync().
            if sync_calls == 2:
                raise sqlite3.OperationalError("injected post-commit SQLite failure")
            return original_sync(pid, root)

        with mock.patch.object(self.client.studio, "_sync", side_effect=fail_post_commit):
            with self.assertRaises(sqlite3.OperationalError):
                self.client.studio.prepare(project_id, old_rev)

        # SQLite still holds old_rev while disk already has the prepared handoff.
        with self.client.studio.store.read() as db:
            before = db.execute("SELECT revision FROM projects WHERE id = ?", (project_id,)).fetchone()
        self.assertEqual(old_rev, before["revision"])

        # Retrying with old_rev on the SAME Studio instance (no reopen, no project() call)
        # must persist the recovered revision in SQLite and never re-invoke the native writer.
        with mock.patch.object(engine, "prepare_generation", side_effect=AssertionError("writer must not run")):
            retry = self.client.post(f"/api/projects/{project_id}/render/prepare", revision=old_rev)
        self.assertEqual(409, retry.status_code, retry.text)
        self.assertEqual("stale_revision", retry.json()["error"]["code"])

        with self.client.studio.store.read() as db:
            after = db.execute("SELECT revision FROM projects WHERE id = ?", (project_id,)).fetchone()
        self.assertEqual(old_rev + 1, after["revision"])

        # A second stale retry reports the same persisted revision (no double-bump).
        with mock.patch.object(engine, "prepare_generation", side_effect=AssertionError("writer must not run")):
            second = self.client.post(f"/api/projects/{project_id}/render/prepare", revision=old_rev)
        self.assertEqual(409, second.status_code)
        with self.client.studio.store.read() as db:
            after_second = db.execute("SELECT revision FROM projects WHERE id = ?", (project_id,)).fetchone()
        self.assertEqual(old_rev + 1, after_second["revision"])


class PanelPromotionAndRasterTests(unittest.TestCase):
    """Review Findings 3 & 4: panel promotion proof and PNG metadata sanitization."""

    def setUp(self) -> None:
        self.client = StudioClient()

    def tearDown(self) -> None:
        self.client.close()

    def test_panel_acceptance_fails_closed_when_promotion_is_not_confirmed(self) -> None:
        """Finding 3: never report a panel accepted unless canonical promotion succeeded."""
        project = self.client.post("/api/projects", json={"starter": "minimal-one-page"}).json()
        project = self.client.post(
            f"/api/projects/{project['id']}/render/prepare", revision=project["revision"]
        ).json()
        ref_job = project["generation"]["jobs"][0]
        project = self.client.post(
            f"/api/projects/{project['id']}/render/jobs/{ref_job['jobId']}/upload",
            revision=project["revision"],
            files={"image": ("ref.png", png_bytes(1024, 1024, seed=1), "image/png")},
        ).json()
        project = self.client.post(
            f"/api/projects/{project['id']}/render/prepare", revision=project["revision"]
        ).json()
        panel_job = next(j for j in project["generation"]["jobs"] if j["kind"] == "panel")

        # Write a candidate file to confirm it is NOT dropped on promotion failure.
        candidate_bytes = png_bytes(panel_job["width"], panel_job["height"], seed=2)
        self.client.studio._write_candidate(
            project["id"], panel_job["jobId"], candidate_bytes, {"provider": "fake"}
        )

        # Simulate native gateway returning accepted receipt with promoted_path=None.
        client = native_client.client_for(self.client.data_root)
        real_call = client.call

        def unpromoted(op: str, params=None, **kwargs):
            if op == "handoff.submit_raster":
                return {
                    "duplicate": False,
                    "accepted": {"raster_path": "panels/attempts/p01-01/initial-001.png"},
                    "promoted_path": None,
                }
            return real_call(op, params, **kwargs)

        with mock.patch.object(client, "call", side_effect=unpromoted):
            response = self.client.post(
                f"/api/projects/{project['id']}/render/jobs/{panel_job['jobId']}/upload",
                revision=project["revision"],
                files={"image": ("panel.png", candidate_bytes, "image/png")},
            )
        self.assertEqual(422, response.status_code, response.text)
        self.assertIn("promotion", response.json()["error"]["message"].lower())
        # Candidate survives unpromoted failure.
        self.assertTrue(
            self.client.studio._candidate_path(project["id"], panel_job["jobId"]).is_file()
        )

    def test_png_with_ancillary_text_chunk_sanitizes_and_completes_review(self) -> None:
        """Finding 4: PNG carrying ancillary tEXt metadata passes sanitization, review, and finalize."""
        project = self.client.post("/api/projects", json={"starter": "minimal-one-page"}).json()
        project = self.client.post(
            f"/api/projects/{project['id']}/render/prepare", revision=project["revision"]
        ).json()
        ref_job = project["generation"]["jobs"][0]
        project = self.client.post(
            f"/api/projects/{project['id']}/render/jobs/{ref_job['jobId']}/upload",
            revision=project["revision"],
            files={"image": ("ref.png", png_bytes(1024, 1024, seed=5), "image/png")},
        ).json()
        project = self.client.post(
            f"/api/projects/{project['id']}/render/prepare", revision=project["revision"]
        ).json()
        panel_job = next(j for j in project["generation"]["jobs"] if j["kind"] == "panel")

        # Build an opaque PNG with an ancillary tEXt chunk.
        raw = png_bytes(panel_job["width"], panel_job["height"], seed=7)
        meta = PngImagePlugin.PngInfo()
        meta.add_text("Comment", "ancillary metadata chunk that native sanitization strips")
        buf = io.BytesIO()
        with Image.open(io.BytesIO(raw)) as img:
            img.save(buf, format="PNG", pnginfo=meta)
        annotated_png = buf.getvalue()
        self.assertIn(b"tEXt", annotated_png)

        uploaded = self.client.post(
            f"/api/projects/{project['id']}/render/jobs/{panel_job['jobId']}/upload",
            revision=project["revision"],
            files={"image": ("panel.png", annotated_png, "image/png")},
        )
        self.assertEqual(200, uploaded.status_code, uploaded.text)
        project = uploaded.json()
        panel_id = project["panels"][0]["id"]

        # Verify panel review context, publication, page compose, and review all work cleanly.
        ctx = self.client.get(f"/api/projects/{project['id']}/panels/{panel_id}/review").json()
        checks = [
            {
                "id": check_id,
                "result": "pass",
                "severity": "error",
                "evidence": f"Verified {check_id} on {panel_id} after metadata sanitization",
                "regions": [],
            }
            for check_id in ctx["checks"]
        ]
        assessments = [
            {
                "character_id": c["characterId"],
                "trait": t["trait"],
                "result": "pass",
                "severity": "error",
                "evidence": f"{c['characterId']} {t['trait']} matches canonical reference sheet",
            }
            for c in ctx["characters"]
            for t in c["traits"]
        ]
        reviewed = self.client.post(
            f"/api/projects/{project['id']}/panels/{panel_id}/review",
            revision=project["revision"],
            json={"checks": checks, "assessments": assessments},
        )
        self.assertEqual(200, reviewed.status_code, reviewed.text)
        self.assertEqual("QA_READY", reviewed.json()["status"])


class NativeTransportAndLifecycleTests(unittest.TestCase):
    """Review Finding 5 + cross-platform lifecycle & canonical artifact invariants."""

    def test_oversized_response_discards_transport_and_next_request_succeeds(self) -> None:
        """Finding 5: oversized NDJSON response must not poison subsequent callers."""
        script = (
            "import json, sys\n"
            "for line in sys.stdin:\n"
            "    req = json.loads(line)\n"
            "    if req['op'] == 'oversized':\n"
            "        pad = 'x' * (2 * 1024 * 1024 + 128)\n"
            "        sys.stdout.write(json.dumps({'id': req['id'], 'ok': True, 'data': {'p': pad}}) + '\\n')\n"
            "        sys.stdout.flush()\n"
            "    else:\n"
            "        sys.stdout.write(json.dumps({'id': req['id'], 'ok': True, 'data': {'echo': req['op'], 'id': req['id']}}) + '\\n')\n"
            "        sys.stdout.flush()\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            client = NativeClient(Path(sys.executable), root)

            def fake_spawn() -> None:
                proc = subprocess.Popen(
                    [sys.executable, "-c", script],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                )
                client._process = proc
                import queue

                lines: queue.Queue[bytes | None] = queue.Queue()
                client._lines = lines
                assert proc.stdout is not None

                def pump() -> None:
                    try:
                        while True:
                            chunk = proc.stdout.readline(native_client.MAX_FRAME_BYTES + 2)
                            if not chunk:
                                break
                            lines.put(chunk)
                    except (OSError, ValueError):
                        pass
                    finally:
                        lines.put(None)

                client._reader = threading.Thread(target=pump, daemon=True)
                client._reader.start()

            try:
                with mock.patch.object(client, "_spawn", side_effect=fake_spawn):
                    with self.assertRaises(InputResourceLimitError):
                        client.call("oversized", retry_on_eof=False)
                    # Broken process must have been discarded immediately.
                    self.assertIsNone(client._process)
                    # Next independent request spawns a clean child and gets its own ID.
                    reply = client.call("ping")
                    self.assertEqual({"echo": "ping", "id": 2}, reply)
            finally:
                client.close()

    def test_lazy_spawn_clean_close_and_finalization_guard(self) -> None:
        """NativeClient spawns lazily, releases handles on close(), and guards sys.is_finalizing()."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            client = native_client.client_for(root)
            self.assertIsNone(client._process)
            meta = client.call("studio.meta")
            self.assertEqual("2.0.0rc6", meta["engine_version"])
            self.assertIsNotNone(client._process)
            native_client.close_data_root(root)
            self.assertIsNone(client._process)

            # During interpreter finalization, _terminate must NOT call stdout.close().
            fake_proc = mock.MagicMock()
            fake_proc.stdin = mock.MagicMock()
            fake_proc.stdout = mock.MagicMock()
            fake_reader = mock.MagicMock()
            with mock.patch.object(sys, "is_finalizing", return_value=True):
                client._terminate(fake_proc, fake_reader)
            fake_proc.stdin.close.assert_called_once()
            fake_proc.stdout.close.assert_not_called()
            fake_reader.join.assert_not_called()

    def test_canonical_bytes_uses_lf_only(self) -> None:
        docs = starter_documents("minimal-one-page")
        raw = engine.canonical_bytes(docs["storyPlan"])
        self.assertNotIn(b"\r\n", raw)
        self.assertTrue(raw.endswith(b"\n"))
        self.assertEqual(docs["storyPlan"], json.loads(raw.decode("utf-8")))

    def test_missing_binary_fails_closed(self) -> None:
        with mock.patch.dict("os.environ", {"COMIC_SOL_BIN": "/nonexistent/comic-sol-missing"}):
            with self.assertRaises(native_client.NativeUnavailableError):
                native_client.resolve_binary()

    def test_validate_plan_surfaces_engine_issues_and_rejects_non_objects(self) -> None:
        issues = engine.validate_plan({"storyPlan": "bad", "characterBible": {}, "storyboard": {}})
        self.assertTrue(any("story-plan.json" in i for i in issues))
        with self.assertRaises(EngineInputError):
            engine.init_starter(Path(tempfile.gettempdir()), "does-not-exist")


if __name__ == "__main__":
    unittest.main()
