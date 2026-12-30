"""The single boundary between Studio and the native Comic Sol engine.

Studio drives the pinned native Rust+Blood ``comic-sol`` binary through
:mod:`comicsol_studio.native_client` (the persistent ``comic-sol studio``
NDJSON gateway plus bounded ``comic-sol --json`` CLI commands). No Python
engine package is imported anywhere in Studio.

Rules kept here:

- Every engine validation, transition, handoff, normalization, lettering,
  composition, review, export, and finalization runs in the native binary.
- Canonical artifacts written by Studio use LF-only sorted UTF-8 JSON and
  atomic replacement, and paths handed to the binary are resolved cleanly
  across Linux, macOS (``/var`` -> ``/private/var``), and Windows.
- Studio never fabricates visual evidence. Review records carry the reviewer
  and method that produced them: the creator in the console, or a named
  vision model.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import secrets
import shutil
import stat
import subprocess
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from functools import cache
from pathlib import Path
from typing import Any

from comicsol_studio import native_client
from comicsol_studio.native_client import (
    NativeClient,
    NativeGatewayError,
    NativeUnavailableError,
    client_for,
    probe_binary,
    resolve_binary,
    run_cli,
)

PLAN_FILES = {
    "storyPlan": "plan/story-plan.json",
    "characterBible": "plan/character-bible.json",
    "storyboard": "plan/storyboard.json",
}
IDENTITY_PACK_FILE = "plan/character-identity-pack.json"
DEFAULT_STYLE = (
    "original high-contrast manga/anime with expressive ink-like linework "
    "and restrained color accents"
)
PANEL_REVIEW_METHOD = "creator-visual-review"
PAGE_REVIEW_METHOD = "creator-visual-review"
TERMINAL = frozenset({"COMPLETE", "COMPLETE_WITH_WARNINGS"})

# Canonical engine constants matching the pinned Rust+Blood engine (ENGINE_COMMIT).
PAGE_WIDTH = 1600
PAGE_HEIGHT = 2400
_MARGIN = 64
_GUTTER = 32
_HERO_HEIGHT = 1176
_PANEL_ID_PATTERN = re.compile(r"^p\d{2}-\d{2}$")
_CHARACTER_TRAITS = (
    "face",
    "hair",
    "age-appearance",
    "clothing",
    "accessories",
    "proportions",
    "immutable-traits",
)
_RESUME_STAGES = (
    "planning",
    "storyboard",
    "generation",
    "lettering",
    "composition",
    "export",
)
_ACCEPTED_DECISIONS = frozenset({"accept", "accept-warning"})
_REPAIR_DECISIONS = frozenset({"regenerate"})
_MAX_JSON_BYTES = 2 * 1024 * 1024
_MAX_READ_BYTES = 128 * 1024 * 1024
_REPARSE_POINT = 0x400  # FILE_ATTRIBUTE_REPARSE_POINT on Windows
# Files whose change does not mean the creator's project changed.
_FINGERPRINT_SKIP_PREFIXES = (".comic-sol.lock", "logs/transactions/")


class EngineInputError(ValueError):
    """The engine refused creator input; `issues` lists each reason."""

    def __init__(self, message: str, issues: Sequence[str] = ()) -> None:
        super().__init__(message)
        self.issues = tuple(issues)


def close_data_root(data_root: Path) -> None:
    """Close any persistent native gateway process bound to ``data_root``."""
    native_client.close_data_root(data_root)


@cache
def _studio_meta() -> dict[str, Any]:
    """Query ``studio.meta`` once from the pinned native binary and cache it."""
    binary = resolve_binary()
    probe_binary(binary)
    with tempfile.TemporaryDirectory(prefix="comicsol-meta-") as temporary:
        root = Path(temporary).resolve()
        request = json.dumps({"id": 1, "op": "studio.meta", "params": {}}).encode("utf-8") + b"\n"
        try:
            completed = subprocess.run(
                [str(binary), "studio", "--root", str(root)],
                input=request,
                capture_output=True,
                timeout=30,
                check=False,
            )
        except (OSError, subprocess.SubprocessError) as error:
            raise NativeUnavailableError("native comic-sol studio.meta probe failed") from error
        line = completed.stdout.splitlines()[0] if completed.stdout else b""
        try:
            envelope = json.loads(line)
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise NativeUnavailableError("native comic-sol studio.meta returned invalid JSON") from error
        if not isinstance(envelope, dict) or envelope.get("ok") is not True:
            raise NativeUnavailableError("native comic-sol studio.meta probe failed")
        data = envelope.get("data")
        if not isinstance(data, dict):
            raise NativeUnavailableError("native comic-sol studio.meta payload is invalid")
        return data


def _studio_binding(project_root: Path) -> tuple[NativeClient, str] | None:
    """Return ``(client, storage_name)`` when ``project_root`` sits under a Studio data root."""
    resolved = project_root.resolve()
    container = resolved.parent
    projects_root = container.parent
    if projects_root.name != "projects":
        return None
    data_root = projects_root.parent
    if not data_root.is_dir():
        return None
    return client_for(data_root), f"{container.name}/{resolved.name}"


def _container_binding(container: Path) -> tuple[NativeClient, str] | None:
    """Return ``(client, container_name)`` when ``container`` sits under ``<data_root>/projects``."""
    resolved = container.resolve()
    projects_root = resolved.parent
    if projects_root.name != "projects":
        return None
    data_root = projects_root.parent
    if not data_root.is_dir():
        return None
    return client_for(data_root), resolved.name


def _error_issues(error: NativeGatewayError) -> tuple[str, ...]:
    if error.issues:
        return error.issues
    if error.reason and str(error.reason) != error.message:
        return (error.message, str(error.reason))
    return (error.message,)


def _atomic_write_bytes(path: Path, payload: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.{secrets.token_hex(6)}.tmp")
    temporary.write_bytes(payload)
    try:
        temporary.replace(path)
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise


def engine_version() -> str:
    return str(_studio_meta()["engine_version"])


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def canonical_bytes(document: object) -> bytes:
    """Canonical LF-only sorted UTF-8 JSON matching the native engine byte-for-byte."""
    return (json.dumps(document, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode("utf-8")


# --------------------------------------------------------------------------- #
# Reading (symlink-safe, contained within project root)
# --------------------------------------------------------------------------- #


def _is_link_or_reparse(path: Path) -> bool:
    if path.is_symlink():
        return True
    try:
        info = path.stat(follow_symlinks=False)
    except OSError:
        return False
    return bool(getattr(info, "st_file_attributes", 0) & _REPARSE_POINT)


def contained(root: Path, relative: str, *, must_exist: bool = False) -> Path:
    if not isinstance(relative, str) or not relative or "\\" in relative or relative.startswith("/"):
        raise ValueError("relative project path is invalid")
    if len(relative) > 1 and relative[1] == ":":
        raise ValueError("relative project path must not contain a drive letter")
    parts = relative.split("/")
    if any(part in {"", ".", ".."} for part in parts):
        raise ValueError("relative project path must stay inside the project")
    base = Path(root).resolve()
    current = base
    for part in parts:
        current = current / part
        if _is_link_or_reparse(current):
            raise ValueError("project path must not traverse symlinks")
    resolved = current.resolve() if current.exists() else current
    try:
        resolved.relative_to(base)
    except ValueError as error:
        raise ValueError("project path escaped project root") from error
    if must_exist and not current.exists():
        raise FileNotFoundError(relative)
    return current


def read_bytes(root: Path, relative: str, *, max_bytes: int | None = None) -> bytes:
    limit = _MAX_READ_BYTES if max_bytes is None else max_bytes
    path = contained(root, relative, must_exist=True)
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise ValueError("project path is not a regular file")
    if info.st_size > limit:
        raise ValueError(f"file exceeds limit of {limit} bytes")
    with path.open("rb") as handle:
        payload = handle.read(limit + 1)
    if len(payload) > limit:
        raise ValueError(f"file exceeds limit of {limit} bytes")
    return payload


def read_json(root: Path, relative: str) -> Any:
    return json.loads(read_bytes(root, relative, max_bytes=_MAX_JSON_BYTES).decode("utf-8"))


def exists(root: Path, relative: str) -> bool:
    try:
        path = contained(root, relative)
        return path.is_file() and not _is_link_or_reparse(path)
    except (OSError, ValueError):
        return False


def manifest(root: Path) -> dict[str, Any]:
    data = read_json(root, "project.json")
    if not isinstance(data, dict):
        raise ValueError("project manifest must be a JSON object")
    return dict(data)


def _panel_review_counts(root: Path, current_manifest: Mapping[str, Any]) -> dict[str, int]:
    counts = {"accepted": 0, "failed": 0, "pending": 0, "unreadable": 0}
    manifest_panels = current_manifest.get("panels")
    expected: set[str] = (
        {
            panel_id
            for panel_id in manifest_panels
            if isinstance(panel_id, str) and _PANEL_ID_PATTERN.fullmatch(panel_id)
        }
        if isinstance(manifest_panels, list)
        else set()
    )
    if exists(root, PLAN_FILES["storyboard"]):
        try:
            storyboard = read_json(root, PLAN_FILES["storyboard"])
            for panel in storyboard_panels(storyboard):
                panel_id = panel.get("id")
                if isinstance(panel_id, str) and _PANEL_ID_PATTERN.fullmatch(panel_id):
                    expected.add(panel_id)
        except (OSError, UnicodeError, ValueError, KeyError):
            pass

    reviewed: set[str] = set()
    try:
        qa_dir = contained(root, "qa/panels")
    except ValueError:
        qa_dir = None
    if qa_dir is not None and qa_dir.is_dir():
        for record_path in sorted(qa_dir.glob("*.json")):
            reviewed.add(record_path.stem)
            try:
                record = read_json(root, f"qa/panels/{record_path.name}")
            except (OSError, UnicodeError, ValueError):
                counts["unreadable"] += 1
                continue
            decision = record.get("decision") if isinstance(record, dict) else None
            if decision in _ACCEPTED_DECISIONS:
                counts["accepted"] += 1
            elif decision in _REPAIR_DECISIONS:
                counts["failed"] += 1
            else:
                counts["pending"] += 1

    counts["pending"] += len(expected - reviewed)
    return counts


def status_summary(root: Path) -> dict[str, Any]:
    """Return the visual project summary backed by the native engine's resume plan."""
    resolved = Path(root).resolve()
    current = manifest(resolved)
    status = str(current.get("status", ""))
    actions_raw = run_cli(["skill", "resume-plan", str(resolved)]).get("data")
    actions = actions_raw if isinstance(actions_raw, list) else []

    stage_actions = {
        action.get("stage"): action
        for action in actions
        if isinstance(action, Mapping) and action.get("artifact") == "stage"
    }
    has_panel_regen = any(
        isinstance(action, Mapping)
        and action.get("stage") == "generation"
        and action.get("artifact") != "stage"
        and action.get("action") == "regenerate"
        for action in actions
    )

    preserved: list[str] = []
    stale_stage: str | None = None
    for stage in _RESUME_STAGES:
        action = stage_actions.get(stage)
        act_name = action.get("action") if isinstance(action, Mapping) else None
        if stale_stage is None and stage == "generation" and has_panel_regen and act_name == "reuse":
            stale_stage = stage
        elif stale_stage is None and act_name == "reuse":
            preserved.append(stage)
        elif stale_stage is None:
            stale_stage = stage

    stages: list[dict[str, str]] = []
    reached_stale = False
    for stage in _RESUME_STAGES:
        if stage in preserved and not reached_stale:
            state = "complete"
        elif stage == stale_stage:
            reached_stale = True
            state = "blocked" if status == "BLOCKED" else "stale"
        else:
            reached_stale = True
            state = "pending"
        stages.append({"stage": stage, "state": state})

    if status == "BLOCKED":
        reason = current.get("blocked_reason")
        if reason == "image-capability-unavailable":
            next_action: dict[str, str] | None = {"required": "image capability available"}
        else:
            next_action = {"resume": str(reason) if isinstance(reason, str) and reason else "blocked"}
    elif stale_stage is None and status in TERMINAL:
        next_action = {"done": "project is complete"}
    elif stale_stage in {"planning", "storyboard", "generation"}:
        next_action = {"agent_required": stale_stage}
    elif stale_stage is not None:
        next_action = {"command": f"comic-sol skill {stale_stage} {resolved}"}
    else:
        next_action = None

    warnings = current.get("warnings")
    return {
        "project_id": current.get("project_id"),
        "status": status,
        "stages": stages,
        "panels": _panel_review_counts(resolved, current),
        "warnings": list(warnings) if isinstance(warnings, list) else [],
        "blocked_reason": current.get("blocked_reason"),
        "next_action": next_action,
    }


def plan_documents(root: Path) -> dict[str, Any]:
    """The three authored plan documents, or `None` for each one not written yet."""
    documents: dict[str, Any] = {}
    for key, relative in PLAN_FILES.items():
        documents[key] = read_json(root, relative) if exists(root, relative) else None
    return documents


def identity_pack(root: Path) -> Any:
    return read_json(root, IDENTITY_PACK_FILE) if exists(root, IDENTITY_PACK_FILE) else None


def storyboard_panels(storyboard: Mapping[str, Any] | None) -> list[dict[str, Any]]:
    if not isinstance(storyboard, Mapping):
        return []
    panels: list[dict[str, Any]] = []
    for page in storyboard.get("pages") or []:
        if isinstance(page, Mapping):
            panels.extend(
                panel
                for panel in page.get("panels") or []
                if isinstance(panel, dict) and isinstance(panel.get("id"), str)
            )
    return panels


def fingerprint(root: Path) -> str:
    """Content digest of the project's regular files, ignoring lock/journal internals.

    A change made outside Studio (an agent session, the engine CLI) changes the digest
    even within the same filesystem timestamp tick, advancing Studio's revision so a
    stale browser gets a conflict instead of overwriting newer work.
    """
    digest = hashlib.sha256()
    base = Path(root)
    for directory, names, files in os.walk(base):
        names.sort()
        for name in sorted(files):
            path = Path(directory, name)
            relative = path.relative_to(base).as_posix()
            if relative.startswith(_FINGERPRINT_SKIP_PREFIXES):
                continue
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode):
                continue
            digest.update(f"{relative}\0{info.st_size}\0".encode("utf-8"))
            with path.open("rb") as handle:
                while chunk := handle.read(65536):
                    digest.update(chunk)
            digest.update(b"\0")
    return digest.hexdigest()


# --------------------------------------------------------------------------- #
# Catalogs (sourced from the native binary)
# --------------------------------------------------------------------------- #


@cache
def _load_starter_bundle(starter_id: str) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    """Materialize one bundled starter from the native binary and cache its three plan docs."""
    with tempfile.TemporaryDirectory(prefix="comicsol-starter-") as temporary:
        output_root = Path(temporary).resolve()
        run_cli(
            [
                "init",
                "--output-root",
                str(output_root),
                "--title",
                starter_id,
                "--starter",
                starter_id,
            ]
        )
        children = [path for path in output_root.iterdir() if path.is_dir()]
        if len(children) != 1:
            raise NativeUnavailableError(f"native starter {starter_id!r} did not initialize")
        project = children[0]
        return (
            read_json(project, PLAN_FILES["storyPlan"]),
            read_json(project, PLAN_FILES["characterBible"]),
            read_json(project, PLAN_FILES["storyboard"]),
        )


def starter_documents(starter_id: str = "dialogue-two-page") -> dict[str, Any]:
    """Return a fresh copy of the three canonical plan documents for a bundled starter."""
    story, bible, storyboard = _load_starter_bundle(starter_id)
    return {
        "storyPlan": json.loads(json.dumps(story)),
        "characterBible": json.loads(json.dumps(bible)),
        "storyboard": json.loads(json.dumps(storyboard)),
    }


def starters() -> list[dict[str, Any]]:
    names = _studio_meta().get("starter_names") or []
    catalog: list[dict[str, Any]] = []
    for starter_id in names:
        story, bible, storyboard = _load_starter_bundle(str(starter_id))
        pages = storyboard.get("pages") or []
        panel_count = sum(len(page.get("panels") or []) for page in pages if isinstance(page, Mapping))
        catalog.append(
            {
                "id": str(starter_id),
                "title": story.get("title"),
                "logline": story.get("logline"),
                "tone": list(story.get("tone") or []),
                "pages": len(pages),
                "panels": panel_count,
                "characters": [
                    character.get("name")
                    for character in bible.get("characters") or []
                    if isinstance(character, Mapping)
                ],
                "layouts": [page.get("layout") for page in pages if isinstance(page, Mapping)],
            }
        )
    return catalog


def layouts() -> dict[str, list[dict[str, int]]]:
    inner_width = PAGE_WIDTH - 2 * _MARGIN
    inner_height = PAGE_HEIGHT - 2 * _MARGIN
    half_width = (inner_width - _GUTTER) // 2
    half_height = (inner_height - _GUTTER) // 2
    third_height = (inner_height - 2 * _GUTTER) // 3
    support_height = inner_height - _GUTTER - _HERO_HEIGHT

    def rect(x: int, y: int, width: int, height: int) -> dict[str, int]:
        return {"x": x, "y": y, "width": width, "height": height}

    return {
        "full-page": [rect(_MARGIN, _MARGIN, inner_width, inner_height)],
        "two-horizontal": [
            rect(_MARGIN, _MARGIN + i * (half_height + _GUTTER), inner_width, half_height)
            for i in range(2)
        ],
        "three-horizontal": [
            rect(_MARGIN, _MARGIN + i * (third_height + _GUTTER), inner_width, third_height)
            for i in range(3)
        ],
        "hero-top-two-bottom": [
            rect(_MARGIN, _MARGIN, inner_width, _HERO_HEIGHT),
            rect(_MARGIN, _MARGIN + _HERO_HEIGHT + _GUTTER, half_width, support_height),
            rect(
                _MARGIN + half_width + _GUTTER,
                _MARGIN + _HERO_HEIGHT + _GUTTER,
                half_width,
                support_height,
            ),
        ],
        "two-top-hero-bottom": [
            rect(_MARGIN, _MARGIN, half_width, support_height),
            rect(_MARGIN + half_width + _GUTTER, _MARGIN, half_width, support_height),
            rect(_MARGIN, _MARGIN + support_height + _GUTTER, inner_width, _HERO_HEIGHT),
        ],
    }


def page_size() -> tuple[int, int]:
    return PAGE_WIDTH, PAGE_HEIGHT


def check_catalog() -> dict[str, Any]:
    meta = _studio_meta()
    return {
        "panel": list(meta["panel_check_ids"]),
        "page": list(meta["subjective_page_check_ids"]),
        "traits": list(_CHARACTER_TRAITS),
    }


# --------------------------------------------------------------------------- #
# Creation and archives
# --------------------------------------------------------------------------- #


def init_project(
    container: Path,
    *,
    title: str,
    source: str,
    language: str,
    mode: str,
    page_count: int,
) -> Path:
    binding = _container_binding(container)
    if binding is not None:
        client, container_name = binding
        try:
            data = client.call(
                "project.create",
                {
                    "container": container_name,
                    "title": title,
                    "source_text": source,
                    "request_settings": {"language": language, "mode": mode},
                    "page_count": page_count,
                },
                retry_on_eof=False,
            )
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
        storage_name = str(data["storage_name"])
        return (client.data_root / "projects" / storage_name).resolve()

    resolved_container = Path(container).resolve()
    with tempfile.TemporaryDirectory(prefix="comicsol-init-") as temporary:
        tmp = Path(temporary).resolve()
        source_path = tmp / "source.txt"
        source_path.write_bytes(source.encode("utf-8"))
        request_path = tmp / "request.json"
        request_path.write_bytes(canonical_bytes({"language": language, "mode": mode}))
        try:
            envelope = run_cli(
                [
                    "init",
                    "--output-root",
                    str(resolved_container),
                    "--title",
                    title,
                    "--source",
                    str(source_path),
                    "--request-json",
                    str(request_path),
                    "--page-count",
                    str(page_count),
                ]
            )
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
        project_id = str(envelope["data"]["project_id"])
        return (resolved_container / project_id).resolve()


def init_starter(container: Path, starter_id: str) -> Path:
    title = _starter_title(starter_id)
    binding = _container_binding(container)
    if binding is not None:
        client, container_name = binding
        try:
            data = client.call(
                "project.create",
                {
                    "container": container_name,
                    "title": title,
                    "starter": starter_id,
                },
                retry_on_eof=False,
            )
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
        root = (client.data_root / "projects" / str(data["storage_name"])).resolve()
    else:
        resolved_container = Path(container).resolve()
        try:
            envelope = run_cli(
                [
                    "init",
                    "--output-root",
                    str(resolved_container),
                    "--title",
                    title,
                    "--starter",
                    starter_id,
                ]
            )
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
        root = (resolved_container / str(envelope["data"]["project_id"])).resolve()

    # A starter ships the plan; Studio adds the derived identity pack and the prompts
    # the handoff contract needs, exactly as it does after the creator saves a plan.
    _publish_prompts_and_identity(root, plan_documents(root))
    return root


def _starter_title(starter_id: str) -> str:
    for entry in starters():
        if entry["id"] == starter_id:
            return str(entry["title"])
    raise EngineInputError("That starter is not in the engine catalog.")


def archive_suffix() -> str:
    return str(_studio_meta()["archive_suffix"])


def import_archive(archive: Path, container: Path) -> Path:
    suffix = archive_suffix()
    if archive.suffix != suffix:
        raise EngineInputError(f"Archives must use the {suffix} suffix.")
    binding = _container_binding(container)
    if binding is not None:
        client, container_name = binding
        staging_root = client.data_root / "staging"
        staging_root.mkdir(parents=True, exist_ok=True)
        resolved_archive = archive.resolve()
        staged_here = resolved_archive.parent == staging_root.resolve()
        if staged_here:
            staged_name = resolved_archive.name
            staged_path: Path | None = None
        else:
            staged_name = client.staging_name(suffix)
            staged_path = staging_root / staged_name
            shutil.copyfile(resolved_archive, staged_path)
        try:
            data = client.call(
                "project.import",
                {
                    "container": container_name,
                    "staging_archive": staged_name,
                },
                retry_on_eof=False,
            )
        except NativeGatewayError as error:
            raise EngineInputError("The engine refused this archive.", _error_issues(error)) from error
        finally:
            if staged_path is not None:
                staged_path.unlink(missing_ok=True)
        return (client.data_root / "projects" / str(data["storage_name"])).resolve()

    try:
        envelope = run_cli(
            [
                "handoff",
                "import",
                str(archive.resolve()),
                "--output-root",
                str(container.resolve()),
            ]
        )
    except NativeGatewayError as error:
        raise EngineInputError("The engine refused this archive.", _error_issues(error)) from error
    return Path(str(envelope["data"]["project_dir"])).resolve()


def export_archive(root: Path, destination: Path) -> Path:
    resolved_dest = Path(destination).resolve()
    resolved_dest.parent.mkdir(parents=True, exist_ok=True)
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        export_dir_name = f"studio-{secrets.token_hex(8)}"
        try:
            data = client.call(
                "project.export",
                {
                    "storage_name": storage_name,
                    "formats": ["archive"],
                    "export_dir_name": export_dir_name,
                    "revision": 1,
                },
                retry_on_eof=False,
            )
        except NativeGatewayError as error:
            raise EngineInputError("The engine could not export this archive.", _error_issues(error)) from error
        rel = str(data["outputs"]["archive"]["export_relative_path"])
        produced = (client.data_root / "project-exports" / rel).resolve()
        try:
            shutil.copyfile(produced, resolved_dest)
        finally:
            shutil.rmtree(client.data_root / "project-exports" / export_dir_name, ignore_errors=True)
        return resolved_dest

    try:
        run_cli(["handoff", "export", str(root.resolve()), "--output", str(resolved_dest)])
    except NativeGatewayError as error:
        raise EngineInputError("The engine could not export this archive.", _error_issues(error)) from error
    return resolved_dest


# --------------------------------------------------------------------------- #
# Planning
# --------------------------------------------------------------------------- #


def _issue_text(issue: object) -> str:
    if isinstance(issue, Mapping):
        path = str(issue.get("path") or "")
        field = str(issue.get("field") or "")
        message = str(issue.get("message") or "")
    else:
        path = str(getattr(issue, "path", "") or "")
        field = str(getattr(issue, "field", "") or "")
        message = str(getattr(issue, "message", str(issue)) or "")
    location = ".".join(part for part in (path, field) if part)
    return f"{location}: {message}" if location else message


def validate_plan(documents: Mapping[str, Any], *, max_pages: int = 4) -> list[str]:
    """Run the native engine's plan, storyboard, and identity validators on unsaved documents."""
    story = documents.get("storyPlan")
    bible = documents.get("characterBible")
    storyboard = documents.get("storyboard")
    issues: list[str] = []
    for key, value in (("storyPlan", story), ("characterBible", bible), ("storyboard", storyboard)):
        if not isinstance(value, dict):
            issues.append(f"{PLAN_FILES[key]}: must be a JSON object")
    if not isinstance(story, dict) or not isinstance(bible, dict) or not isinstance(storyboard, dict):
        return issues

    pages = storyboard.get("pages")
    if isinstance(pages, list) and not 1 <= len(pages) <= max_pages:
        issues.append(f"storyboard.pages: a comic has 1 to {max_pages} pages")

    known = {
        character.get("id")
        for character in bible.get("characters") or []
        if isinstance(character, dict)
    }
    for scene in story.get("scenes") or []:
        if isinstance(scene, dict):
            for character_id in scene.get("characters") or []:
                if character_id not in known:
                    issues.append(
                        f"story-plan.scenes.{scene.get('id')}: unknown character {character_id!r}"
                    )

    page_count = len(pages) if isinstance(pages, list) and 1 <= len(pages) <= 4 else 1
    with tempfile.TemporaryDirectory(prefix="comicsol-validate-") as temporary:
        tmp = Path(temporary).resolve()
        source_path = tmp / "source.txt"
        source_path.write_bytes(b"Validation probe source.")
        request_path = tmp / "request.json"
        request_path.write_bytes(canonical_bytes({"language": "en", "mode": "short_prompt"}))
        output_root = tmp / "out"
        output_root.mkdir()
        init_env = run_cli(
            [
                "init",
                "--output-root",
                str(output_root),
                "--title",
                "Plan Validation",
                "--source",
                str(source_path),
                "--request-json",
                str(request_path),
                "--page-count",
                str(page_count),
            ]
        )
        project = output_root / str(init_env["data"]["project_id"])
        for key, relative in PLAN_FILES.items():
            _atomic_write_bytes(project / relative, canonical_bytes(documents[key]))

        # Validate plan + storyboard via the native Rust validator.
        val_env = run_cli(
            ["validate", "--stage", "storyboard", str(project)],
            allow_error_envelope=True,
        )
        raw_issues = val_env.get("data")
        if isinstance(raw_issues, list):
            for item in raw_issues:
                # Filter out manifest-binding mismatches since validate_plan runs on
                # unsaved documents before project.json is updated.
                if isinstance(item, Mapping) and item.get("path") == "project.json":
                    continue
                issues.append(_issue_text(item))

        if not issues:
            # Verify canonical identity-pack derivation through the native binary.
            try:
                run_cli(
                    [
                        "skill",
                        "character-identity",
                        str(project),
                        "--derive",
                        "--allow-missing-references",
                    ]
                )
            except NativeGatewayError as error:
                issues.append(f"character-identity-pack: {error.message}")

    return list(dict.fromkeys(issues))


def publish_plan(root: Path, documents: Mapping[str, Any]) -> None:
    """Make the creator's plan canonical and advance the project to `STORYBOARDED`.

    A project that already moved past planning is invalidated from planning first
    (the engine keeps artifacts and its cache decides what must be redone).
    """
    issues = validate_plan(documents)
    if issues:
        raise EngineInputError("The plan does not pass the engine's validation.", issues)

    resolved = Path(root).resolve()
    current = manifest(resolved)
    status = current.get("status")
    try:
        if status == "BLOCKED":
            run_cli(["resume", str(resolved)])
            status = manifest(resolved).get("status")
        if status != "INIT":
            run_cli(["skill", "invalidate", str(resolved), "--from", "planning"])
        for key, relative in PLAN_FILES.items():
            _atomic_write_bytes(resolved / relative, canonical_bytes(documents[key]))
        run_cli(["bind-plan", str(resolved)])
        _publish_prompts_and_identity(resolved, documents)

        plan_check = run_cli(["validate", "--stage", "plan", str(resolved)], allow_error_envelope=True)
        if plan_check.get("ok") is not True:
            raw = plan_check.get("data")
            found = [_issue_text(item) for item in raw] if isinstance(raw, list) else []
            raise EngineInputError("The plan does not pass the engine's validation.", found)

        status = manifest(resolved)["status"]
        if status == "INIT":
            run_cli(["skill", "record-stage", str(resolved), "planning"])
            run_cli(["skill", "transition", str(resolved), "PLANNED"])
            status = "PLANNED"
        if status == "PLANNED":
            run_cli(["skill", "transition", str(resolved), "SCRIPTED"])
            status = "SCRIPTED"

        board_check = run_cli(
            ["validate", "--stage", "storyboard", str(resolved)], allow_error_envelope=True
        )
        if board_check.get("ok") is not True:
            raw = board_check.get("data")
            found = [_issue_text(item) for item in raw] if isinstance(raw, list) else []
            raise EngineInputError("The storyboard does not pass the engine's validation.", found)

        run_cli(["skill", "record-stage", str(resolved), "storyboard"])
        if status == "SCRIPTED":
            run_cli(["skill", "transition", str(resolved), "STORYBOARDED"])
    except NativeGatewayError as error:
        raise EngineInputError(error.message, _error_issues(error)) from error


def _identity_prompt_block(pack: Mapping[str, Any], character_ids: Sequence[str]) -> str:
    """Format the canonical IDENTITY LOCK block matching ``comic-sol skill character-identity --panel``."""
    seen: list[str] = []
    for cid in character_ids:
        if cid not in seen:
            seen.append(cid)
    entries = {
        entry.get("id"): entry
        for entry in pack.get("characters") or []
        if isinstance(entry, Mapping) and isinstance(entry.get("id"), str)
    }
    missing = sorted(cid for cid in seen if cid not in entries)
    if missing:
        raise EngineInputError(f"identity pack has no entry for: {', '.join(missing)}")
    lines = ["IDENTITY LOCK (character-identity-pack 1.0)"]
    for entry in pack.get("characters") or []:
        if not isinstance(entry, Mapping):
            continue
        entry_id = entry.get("id")
        if entry_id not in seen:
            continue
        traits = entry.get("immutable_traits") or {}
        wardrobe = entry.get("wardrobe") or {}
        proportions = entry.get("proportions") or {}
        build_parts = [str(proportions.get("build") or "")]
        build_parts.extend(str(note) for note in proportions.get("notes") or [])
        lines.extend(
            [
                f"- {entry_id}",
                "  immutable: "
                + "; ".join(str(traits.get(key) or "") for key in ("silhouette", "face", "hair")),
                "  invariants: " + "; ".join(str(item) for item in traits.get("invariants") or []),
                "  proportions: " + "; ".join(build_parts),
                f"  wardrobe: {wardrobe.get('base') or ''}",
            ]
        )
        accessories = [str(item) for item in wardrobe.get("accessories") or []]
        if accessories:
            lines.append("  accessories: " + "; ".join(accessories))
        lines.append("  palette: " + "; ".join(str(item) for item in wardrobe.get("palette") or []))
        avoid = [str(item) for item in entry.get("avoid") or []]
        if avoid:
            lines.append("  avoid: " + "; ".join(avoid))
        views = [
            f"{view.get('view') or ''}={view.get('path') or ''}"
            for view in entry.get("reference_views") or []
            if isinstance(view, Mapping)
        ]
        lines.append("  reference views: " + "; ".join(views))
    return "\n".join(lines)


def _publish_prompts_and_identity(root: Path, documents: Mapping[str, Any]) -> None:
    resolved = Path(root).resolve()
    try:
        run_cli(
            [
                "skill",
                "character-identity",
                str(resolved),
                "--derive",
                "--allow-missing-references",
            ]
        )
    except NativeGatewayError as error:
        raise EngineInputError("The engine could not derive the identity pack.", _error_issues(error)) from error
    pack = identity_pack(resolved)
    if not isinstance(pack, Mapping):
        raise EngineInputError("The engine could not derive the identity pack.")
    prompts = authored_prompts(
        documents["storyPlan"], documents["characterBible"], documents["storyboard"], pack
    )
    for relative, text in prompts.items():
        _atomic_write_bytes(contained(resolved, relative), text.encode("utf-8"))


def authored_prompts(
    story: Mapping[str, Any],
    bible: Mapping[str, Any],
    storyboard: Mapping[str, Any],
    pack: Mapping[str, Any],
    *,
    style: str = DEFAULT_STYLE,
) -> dict[str, str]:
    """Write the reference and panel prompts the handoff contract requires.

    Each panel prompt embeds the engine's identity block verbatim, as the workflow asks,
    so a retry or a resume reuses the same identity context.
    """
    title = str(story.get("title") or "Untitled")
    scenes = {
        scene.get("id"): scene for scene in story.get("scenes") or [] if isinstance(scene, dict)
    }
    prompts: dict[str, str] = {}
    for character in bible.get("characters") or []:
        fingerprint_fields = character.get("visual_fingerprint") or {}
        lines = [
            f'Character reference for the comic "{title}".',
            f"Style: {style}.",
            f"Draw {character.get('name')} ({character.get('role')}, {character.get('age_band')}) "
            "as one clean, full-figure, front three-quarter canonical view on a plain light "
            "neutral background, evenly lit, nothing cropped.",
            f"Silhouette: {fingerprint_fields.get('silhouette')}.",
            f"Face: {fingerprint_fields.get('face')}.",
            f"Hair: {fingerprint_fields.get('hair')}.",
            f"Wardrobe: {fingerprint_fields.get('wardrobe')}.",
            "Palette: " + ", ".join(fingerprint_fields.get("palette") or []) + ".",
        ]
        props = fingerprint_fields.get("signature_props") or []
        if props:
            lines.append("Signature props: " + ", ".join(props) + ".")
        lines.append(
            "Always visible: " + "; ".join(fingerprint_fields.get("invariants") or []) + "."
        )
        avoid = [*(fingerprint_fields.get("avoid") or []), "text", "lettering", "logos", "watermarks"]
        lines.append("Do not draw: " + ", ".join(dict.fromkeys(avoid)) + ".")
        prompts[f"prompts/references/{character['id']}.txt"] = "\n".join(lines) + "\n"

    for page in storyboard.get("pages") or []:
        for panel in page.get("panels") or []:
            scene = scenes.get(panel.get("scene_id")) or {}
            character_ids = [c for c in panel.get("characters") or [] if isinstance(c, str)]
            texts = [item for item in panel.get("text") or [] if isinstance(item, dict)]
            generated_sfx = [
                item.get("content")
                for item in texts
                if item.get("kind") == "sfx"
                and item.get("render_mode", "generated-visual") == "generated-visual"
            ]
            lettering_anchors = sorted(
                {
                    str(item.get("anchor"))
                    for item in texts
                    if not (
                        item.get("kind") == "sfx"
                        and item.get("render_mode", "generated-visual") == "generated-visual"
                    )
                }
            )
            lines = [
                f'Comic panel {panel.get("id")} for "{title}", page {page.get("number")}, '
                f'panel {panel.get("order")}.',
                f"Style: {style}.",
                f"Scene: {scene.get('location')}, {scene.get('time')}. "
                f"Continuity anchor: {scene.get('continuity_anchor')}.",
                f"Beat: {panel.get('beat')}",
                f"Shot: {panel.get('shot')}.",
                f"Composition: {panel.get('composition')}.",
                f"Action: {panel.get('action')}",
                f"Expression: {panel.get('expression')}.",
                f"Lighting: {panel.get('lighting')}.",
            ]
            continuity = panel.get("continuity") or []
            if continuity:
                lines.append("Keep exactly: " + "; ".join(continuity) + ".")
            if character_ids:
                lines.append(_identity_prompt_block(pack, character_ids))
            if generated_sfx:
                lines.append(
                    "Integrate each of these sound effects exactly once, spelled exactly: "
                    + ", ".join(f'"{content}"' for content in generated_sfx)
                    + "."
                )
            else:
                lines.append("Draw no sound effects.")
            if lettering_anchors:
                lines.append(
                    "Keep calm, uncluttered space for lettering near: "
                    + ", ".join(lettering_anchors)
                    + "."
                )
            negative = [
                "speech bubbles",
                "dialogue",
                "captions",
                "lettering",
                "logos",
                "signatures",
                "watermarks",
                *(panel.get("negative") or []),
            ]
            lines.append("Do not draw: " + ", ".join(dict.fromkeys(negative)) + ".")
            prompts[f"prompts/panels/{panel['id']}.txt"] = "\n".join(lines) + "\n"
    return prompts


# --------------------------------------------------------------------------- #
# Generation handoff
# --------------------------------------------------------------------------- #


def prepare_generation(root: Path) -> dict[str, Any]:
    status = manifest(root).get("status")
    if status in {"INIT", "PLANNED", "SCRIPTED"}:
        raise EngineInputError("Save a complete plan before rendering.")
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        try:
            data = client.call(
                "handoff.prepare", {"storage_name": storage_name}, retry_on_eof=False
            )
        except NativeGatewayError as error:
            raise EngineInputError("The engine could not prepare render jobs.", _error_issues(error)) from error
        return dict(data["prepared"])
    try:
        envelope = run_cli(["handoff", "prepare", str(root.resolve())])
    except NativeGatewayError as error:
        raise EngineInputError("The engine could not prepare render jobs.", _error_issues(error)) from error
    return dict(envelope["data"])


def inspect_generation(root: Path) -> dict[str, Any]:
    if not exists(root, "handoff/manifest.json"):
        return {"prepared": False, "jobs": [], "phase": None, "next_action": None}
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        data = client.call("handoff.inspect", {"storage_name": storage_name})
        inspection = dict(data["inspection"])
    else:
        inspection = dict(run_cli(["handoff", "inspect", str(root.resolve())])["data"])
    inspection.setdefault("prepared", True)
    return inspection


@dataclass(frozen=True)
class JobBrief:
    job_id: str
    subject_kind: str
    subject_id: str
    status: str
    attempt: int
    prompt: str
    width: int
    height: int
    exact_dimensions: bool
    aspect_ratio: str | None
    references: tuple[str, ...]


def job_briefs(root: Path, inspection: Mapping[str, Any] | None = None) -> list[JobBrief]:
    if inspection is None:
        inspection = inspect_generation(root)
    briefs = []
    for state in inspection.get("jobs", []):
        job = read_json(root, state["path"])
        dimensions = job.get("requested_dimensions")
        exact = isinstance(dimensions, Mapping)
        width = int(dimensions["width"]) if exact else 1024
        height = int(dimensions["height"]) if exact else 1024
        attempt = state.get("next_attempt")
        if not isinstance(attempt, int) or isinstance(attempt, bool):
            attempt = max(1, int(state.get("attempts_used") or 1))
        briefs.append(
            JobBrief(
                job_id=state["job_id"],
                subject_kind=state["subject_kind"],
                subject_id=state["subject_id"],
                status=state["status"],
                attempt=attempt,
                prompt=read_bytes(root, job["prompt_path"]).decode("utf-8"),
                width=width,
                height=height,
                exact_dimensions=exact,
                aspect_ratio=job.get("requested_aspect_ratio"),
                references=tuple(item["path"] for item in job.get("references") or []),
            )
        )
    return briefs


def job_brief(root: Path, job_id: str) -> JobBrief:
    for brief in job_briefs(root):
        if brief.job_id == job_id:
            return brief
    raise EngineInputError("That render job is not part of the current handoff.")


def accept_raster(
    root: Path,
    job_id: str,
    raster: Path,
    *,
    executor_id: str,
    provider: str | None,
    model: str | None,
    used_references: bool,
) -> dict[str, Any]:
    """Hand one PNG to the native engine's result intake; require canonical promotion for panels."""
    brief = job_brief(root, job_id)
    if brief.status != "ready":
        raise EngineInputError(f"This job is {brief.status}, not ready for a new image.")
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        staging_root = client.data_root / "staging"
        staging_root.mkdir(parents=True, exist_ok=True)
        staged_name = client.staging_name(".png")
        staged_path = staging_root / staged_name
        shutil.copyfile(raster.resolve(), staged_path)
        params: dict[str, Any] = {
            "storage_name": storage_name,
            "job_id": job_id,
            "attempt": brief.attempt,
            "staging_raster": staged_name,
            "media_type": "image/png",
            "executor_kind": "external-tool",
            "executor_id": executor_id,
            "capabilities_used": {
                "dimensions": True,
                "localized_edit": False,
                "reference_images": used_references,
            },
        }
        if provider is not None:
            params["provider"] = provider
        if model is not None:
            params["model"] = model
        try:
            data = client.call("handoff.submit_raster", params, retry_on_eof=False)
        except NativeGatewayError as error:
            raise EngineInputError("The engine refused this image.", _error_issues(error)) from error
        finally:
            staged_path.unlink(missing_ok=True)
        # Never report a panel job accepted unless the native engine confirmed
        # canonical promotion into panels/raw/<panel_id>.png.
        if brief.subject_kind == "panel":
            promoted = data.get("promoted_path")
            if not isinstance(promoted, str) or not promoted:
                raise EngineInputError(
                    "The engine accepted the attempt but did not confirm panel promotion."
                )
        return dict(data["accepted"])

    args = [
        "handoff",
        "accept-result",
        str(root.resolve()),
        "--job-id",
        job_id,
        "--attempt",
        str(brief.attempt),
        "--raster",
        str(raster.resolve()),
        "--executor-kind",
        "external-tool",
        "--executor-id",
        executor_id,
        "--used-dimensions",
    ]
    if used_references:
        args.append("--used-reference-images")
    if provider:
        args.extend(["--provider", provider])
    if model:
        args.extend(["--model", model])
    if brief.subject_kind == "reference":
        args.append("--approve-reference")
    try:
        accepted = dict(run_cli(args)["data"])
        if brief.subject_kind == "panel" and accepted.get("duplicate") is not True:
            run_cli(
                [
                    "skill",
                    "promote-attempt",
                    str(root.resolve()),
                    brief.subject_id,
                    str(accepted["raster_path"]),
                ]
            )
    except NativeGatewayError as error:
        raise EngineInputError("The engine refused this image.", _error_issues(error)) from error
    return accepted


# --------------------------------------------------------------------------- #
# Panel review
# --------------------------------------------------------------------------- #


def _panel(root: Path, panel_id: str) -> dict[str, Any]:
    if _PANEL_ID_PATTERN.fullmatch(str(panel_id)) is None:
        raise EngineInputError("That panel ID is not valid.")
    for panel in storyboard_panels(read_json(root, PLAN_FILES["storyboard"])):
        if panel["id"] == panel_id:
            return panel
    raise EngineInputError("That panel is not in the current storyboard.")


def panel_review_context(root: Path, panel_id: str) -> dict[str, Any]:
    panel = _panel(root, panel_id)
    if not exists(root, f"panels/raw/{panel_id}.png"):
        raise EngineInputError("This panel has no accepted image to review yet.")
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        try:
            data = client.call(
                "review.panel_input",
                {"storage_name": storage_name, "panel_id": panel_id},
            )
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
        context = data["context"]
        raw_sha256 = str(data["raw_sha256"])
        checks = list(data["check_ids"])
    else:
        try:
            context = run_cli(["skill", "character-quality", str(root.resolve()), "--context", panel_id])["data"]
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
        raw_sha256 = hashlib.sha256(read_bytes(root, f"panels/raw/{panel_id}.png")).hexdigest()
        checks = list(_studio_meta()["panel_check_ids"])

    record = read_json(root, f"qa/panels/{panel_id}.json") if exists(root, f"qa/panels/{panel_id}.json") else None
    return {
        "panel": panel,
        "rawSha256": raw_sha256,
        "checks": checks,
        "characters": [
            {
                "characterId": character["character_id"],
                "traits": [
                    {"trait": trait["trait"], "expected": trait["expected"]}
                    for trait in character["traits"]
                ],
            }
            for character in context.get("characters") or []
        ],
        "record": record,
    }


def _stale_panel_ids(root: Path) -> set[str]:
    """Return panel IDs whose existing QA record fails native validation/provenance."""
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        data = client.call("project.run_qa", {"storage_name": storage_name, "stage": "panels"})
        issues = data.get("qa", {}).get("issues") or []
    else:
        envelope = run_cli(["validate", "--stage", "panels", str(root.resolve())], allow_error_envelope=True)
        issues = envelope.get("data") if isinstance(envelope.get("data"), list) else []

    stale: set[str] = set()
    for issue in issues:
        if not isinstance(issue, Mapping):
            continue
        path = str(issue.get("path") or "")
        if path.startswith("qa/panels/") and path.endswith(".json"):
            stale.add(path[len("qa/panels/") : -len(".json")])
    return stale


def panel_decision(root: Path, panel_id: str) -> str | None:
    """`accept`, `accept-warning`, `regenerate`, `stale` (review no longer current), or None."""
    relative = f"qa/panels/{panel_id}.json"
    if not exists(root, relative):
        return None
    try:
        record = read_json(root, relative)
    except (OSError, ValueError):
        return "stale"
    if not isinstance(record, Mapping):
        return "stale"
    decision = record.get("decision")
    if decision not in {"accept", "accept-warning", "regenerate"}:
        return "stale"
    if panel_id in _stale_panel_ids(root):
        return "stale"
    return str(decision)


def panels_accepted(root: Path) -> bool:
    panels = storyboard_panels(read_json(root, PLAN_FILES["storyboard"]))
    if not panels:
        return False
    stale = _stale_panel_ids(root)
    for panel in panels:
        pid = panel["id"]
        relative = f"qa/panels/{pid}.json"
        if pid in stale or not exists(root, relative):
            return False
        record = read_json(root, relative)
        if not isinstance(record, Mapping) or record.get("decision") not in _ACCEPTED_DECISIONS:
            return False
    return True


def publish_panel_review(
    root: Path,
    panel_id: str,
    checks: Sequence[Mapping[str, Any]],
    assessments: Sequence[Mapping[str, Any]],
    *,
    method: str,
    reviewer: str,
) -> dict[str, Any]:
    """Publish one panel-QA record (schema 2.0) via the native gateway and advance when all pass."""
    _panel(root, panel_id)
    if not exists(root, f"panels/raw/{panel_id}.png"):
        raise EngineInputError("This panel has no accepted image to review yet.")
    expected_ids = list(_studio_meta()["panel_check_ids"])
    if [check.get("id") if isinstance(check, Mapping) else None for check in checks] != expected_ids:
        raise EngineInputError(
            "A panel review lists these checks in order: " + ", ".join(expected_ids) + "."
        )
    if not all(isinstance(item, Mapping) for item in assessments):
        raise EngineInputError("Character assessments must be objects.")

    normalized_checks = [
        {
            "id": check.get("id"),
            "result": check.get("result"),
            "severity": check.get("severity"),
            "evidence": " ".join(str(check.get("evidence") or "").split()),
            "method": method,
            "reviewer": reviewer,
            "regions": list(check.get("regions") or []),
        }
        for check in checks
    ]

    binding = _studio_binding(root)
    if binding is None:
        raise EngineInputError("Panel reviews require a Studio-managed project data root.")
    client, storage_name = binding
    try:
        data = client.call(
            "review.publish_panel",
            {
                "storage_name": storage_name,
                "panel_id": panel_id,
                "checks": normalized_checks,
                "character_assessments": [dict(item) for item in assessments],
                "reviewed_at": utc_now(),
            },
            retry_on_eof=False,
        )
    except NativeGatewayError as error:
        raise EngineInputError("The engine refused this review.", _error_issues(error)) from error
    return dict(data["record"])


# --------------------------------------------------------------------------- #
# Pages: letter, compose, review, finalize
# --------------------------------------------------------------------------- #


def compose_pages(root: Path) -> list[str]:
    if not panels_accepted(root):
        raise EngineInputError("Accept every panel before composing pages.")
    status = manifest(root)["status"]
    if status not in {"QA_READY", "LETTERED", "COMPOSED"}:
        raise EngineInputError("This project is not ready to compose pages.")
    binding = _studio_binding(root)
    if binding is None:
        raise EngineInputError("Page composition requires a Studio-managed project data root.")
    client, storage_name = binding
    try:
        client.call("pages.prepare", {"storage_name": storage_name}, retry_on_eof=False)
    except NativeGatewayError as error:
        raise EngineInputError("Lettering or composition failed.", _error_issues(error)) from error
    page_count = manifest(root)["settings"]["page_count"]
    return [f"pages/page-{number:03d}.png" for number in range(1, page_count + 1)]


def _page(root: Path, number: int) -> dict[str, Any]:
    storyboard = read_json(root, PLAN_FILES["storyboard"])
    for page in storyboard.get("pages") or []:
        if page.get("number") == number:
            return page
    raise EngineInputError("That page is not in the current storyboard.")


def page_review_context(root: Path, number: int) -> dict[str, Any]:
    page = _page(root, number)
    if manifest(root)["status"] not in {"COMPOSED", "EXPORTED", *TERMINAL}:
        raise EngineInputError("Compose the pages before reviewing them.")
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        try:
            data = client.call(
                "review.page_input",
                {"storage_name": storage_name, "page_number": number},
            )
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error
    else:
        try:
            data = run_cli(
                ["skill", "page-quality", str(root.resolve()), "--page", str(number), "--context"]
            )["data"]
        except NativeGatewayError as error:
            raise EngineInputError(error.message, _error_issues(error)) from error

    # Enrich dialogue targets with authored dialogue content from the storyboard.
    content_map: dict[tuple[str, str], Any] = {}
    for panel in page.get("panels") or []:
        pid = panel.get("id")
        for item in panel.get("text") or []:
            if item.get("kind") == "dialogue":
                content_map[(str(pid), str(item.get("id")))] = item.get("content")

    balloons = [
        {
            "panelId": target["panel_id"],
            "textId": target["text_id"],
            "speaker": target.get("speaker"),
            "content": content_map.get((str(target["panel_id"]), str(target["text_id"]))),
            "voiceSource": target.get("voice_source"),
            "speakerAnchor": target.get("speaker_anchor"),
            "tip": target.get("tip"),
        }
        for target in data.get("dialogue_targets") or []
    ]

    record = data.get("existing_record")
    stale: bool | None = None
    if record is not None:
        qa_path = f"qa/pages/page-{number:03d}.json"
        issues = validate(root, "all")
        stale = any(item.startswith(qa_path) for item in issues)

    page_png = f"pages/page-{number:03d}.png"
    return {
        "number": number,
        "pageSha256": hashlib.sha256(read_bytes(root, page_png)).hexdigest()
        if exists(root, page_png)
        else None,
        "page": page,
        "checks": list(data.get("subjective_check_ids") or _studio_meta()["subjective_page_check_ids"]),
        "balloons": balloons,
        "record": record,
        "recordStale": stale,
    }


def publish_page_review(
    root: Path,
    number: int,
    checks: Sequence[Mapping[str, Any]],
    balloon_results: Mapping[str, str],
    *,
    method: str,
    reviewer: str,
) -> dict[str, Any]:
    """Publish one page-QA record via the native gateway."""
    context = page_review_context(root, number)
    regions = []
    for balloon in context["balloons"]:
        key = f"{balloon['panelId']}/{balloon['textId']}"
        result = balloon_results.get(key)
        if result not in {"pass", "fail"}:
            raise EngineInputError("Mark every balloon tail as pass or fail.", (key,))
        regions.append(
            {
                "panel_id": balloon["panelId"],
                "text_id": balloon["textId"],
                "speaker": balloon["speaker"],
                "voice_source": balloon["voiceSource"],
                "speaker_anchor": balloon["speakerAnchor"],
                "tip": balloon["tip"],
                "result": result,
            }
        )
    visual = [
        {
            "id": check.get("id"),
            "result": check.get("result"),
            "severity": check.get("severity"),
            "evidence": " ".join(str(check.get("evidence") or "").split()),
            "method": method,
            "reviewer": reviewer,
            "regions": regions if check.get("id") == "bubble-tail-direction" else [],
        }
        for check in checks
    ]
    binding = _studio_binding(root)
    if binding is None:
        raise EngineInputError("Page reviews require a Studio-managed project data root.")
    client, storage_name = binding
    try:
        data = client.call(
            "review.publish_page",
            {
                "storage_name": storage_name,
                "page_number": number,
                "checks": visual,
                "reviewer": reviewer,
                "reviewed_at": utc_now(),
            },
            retry_on_eof=False,
        )
    except NativeGatewayError as error:
        raise EngineInputError("The engine refused this page review.", _error_issues(error)) from error
    return dict(data["record"])


def pages_reviewed(root: Path) -> bool:
    page_count = manifest(root)["settings"]["page_count"]
    issues = validate(root, "all")
    for number in range(1, page_count + 1):
        relative = f"qa/pages/page-{number:03d}.json"
        if not exists(root, relative):
            return False
        if any(item.startswith(relative) for item in issues):
            return False
        if read_json(root, relative).get("decision") not in _ACCEPTED_DECISIONS:
            return False
    return True


def finalize(root: Path) -> dict[str, Any]:
    if not panels_accepted(root):
        raise EngineInputError("Accept every panel before finishing the comic.")
    if not pages_reviewed(root):
        raise EngineInputError("Review and accept every composed page before finishing.")
    binding = _studio_binding(root)
    if binding is None:
        raise EngineInputError("Finalization requires a Studio-managed project data root.")
    client, storage_name = binding
    try:
        data = client.call("project.finalize", {"storage_name": storage_name}, retry_on_eof=False)
    except NativeGatewayError as error:
        raise EngineInputError("The engine could not finish the comic.", _error_issues(error)) from error
    return dict(data["result"])


def validate(root: Path, stage: str = "all") -> list[str]:
    binding = _studio_binding(root)
    if binding is not None:
        client, storage_name = binding
        data = client.call("project.run_qa", {"storage_name": storage_name, "stage": stage})
        raw_issues = data.get("qa", {}).get("issues") or []
    else:
        envelope = run_cli(["validate", "--stage", stage, str(root.resolve())], allow_error_envelope=True)
        raw_issues = envelope.get("data") if isinstance(envelope.get("data"), list) else []
    return [_issue_text(issue) for issue in raw_issues]


def engine_events(root: Path, limit: int = 200) -> list[dict[str, Any]]:
    if not exists(root, "logs/events.jsonl"):
        return []
    lines = read_bytes(root, "logs/events.jsonl").decode("utf-8").splitlines()
    events = []
    for line in lines[-limit:]:
        try:
            events.append(json.loads(line))
        except ValueError:
            continue
    return events
