"""Studio configuration: one absolute data root, served on a loopback address only."""

from __future__ import annotations

import ipaddress
import re
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlsplit

DATA_ROOT_VAR = "COMICSOL_STUDIO_DATA_ROOT"
PUBLIC_ORIGIN_VAR = "COMICSOL_STUDIO_PUBLIC_ORIGIN"
HOST_VAR = "COMICSOL_STUDIO_HOST"
PORT_VAR = "COMICSOL_STUDIO_PORT"
ALLOW_BRIDGE_BIND_VAR = "COMICSOL_STUDIO_ALLOW_BRIDGE_BIND"
DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 8766

OPENAI_KEY_VAR = "OPENAI_API_KEY"
ANTHROPIC_KEY_VAR = "ANTHROPIC_API_KEY"
OPENAI_IMAGE_MODEL_VAR = "COMICSOL_STUDIO_OPENAI_IMAGE_MODEL"
OPENAI_TEXT_MODEL_VAR = "COMICSOL_STUDIO_OPENAI_TEXT_MODEL"
ANTHROPIC_TEXT_MODEL_VAR = "COMICSOL_STUDIO_ANTHROPIC_TEXT_MODEL"
DEFAULT_OPENAI_IMAGE_MODEL = "gpt-image-2"
DEFAULT_OPENAI_TEXT_MODEL = "gpt-5.4-mini"
DEFAULT_ANTHROPIC_TEXT_MODEL = "claude-opus-5-5"

_MODEL_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.:@/-]{0,127}\Z")


# Accept DNS hostnames only; the public listener always uses Cloudflare HTTPS.
_PUBLIC_DNS_NAME = re.compile(
    r"(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+"
    r"[a-z](?:[a-z0-9-]{0,61}[a-z0-9])?\Z"
)


class ConfigError(ValueError):
    """The requested configuration is unsafe or incomplete."""


def is_loopback(host: str) -> bool:
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host.strip("[]")).is_loopback
    except ValueError:
        return False


@dataclass(frozen=True)
class ProviderKeys:
    """Provider credentials read from the launching environment. Never sent to the page."""

    openai: str | None = None
    anthropic: str | None = None
    openai_image_model: str = DEFAULT_OPENAI_IMAGE_MODEL
    openai_text_model: str = DEFAULT_OPENAI_TEXT_MODEL
    anthropic_text_model: str = DEFAULT_ANTHROPIC_TEXT_MODEL

    def __repr__(self) -> str:  # keys must never reach logs
        return (
            f"ProviderKeys(openai={'set' if self.openai else 'unset'}, "
            f"anthropic={'set' if self.anthropic else 'unset'})"
        )

    @classmethod
    def from_env(cls, environ: Mapping[str, str]) -> ProviderKeys:
        def model(variable: str, default: str) -> str:
            value = environ.get(variable, default).strip()
            if not _MODEL_ID.fullmatch(value):
                raise ConfigError(f"{variable} is not a valid model identifier")
            return value

        return cls(
            openai=environ.get(OPENAI_KEY_VAR, "").strip() or None,
            anthropic=environ.get(ANTHROPIC_KEY_VAR, "").strip() or None,
            openai_image_model=model(OPENAI_IMAGE_MODEL_VAR, DEFAULT_OPENAI_IMAGE_MODEL),
            openai_text_model=model(OPENAI_TEXT_MODEL_VAR, DEFAULT_OPENAI_TEXT_MODEL),
            anthropic_text_model=model(ANTHROPIC_TEXT_MODEL_VAR, DEFAULT_ANTHROPIC_TEXT_MODEL),
        )


@dataclass(frozen=True)
class StudioConfig:
    data_root: Path
    host: str = DEFAULT_HOST
    port: int = DEFAULT_PORT
    keys: ProviderKeys = field(default_factory=ProviderKeys)
    public_origin: str | None = None
    allow_non_loopback: bool = False

    def __post_init__(self) -> None:
        if not self.data_root.is_absolute():
            raise ConfigError(f"{DATA_ROOT_VAR} must be an absolute path")
        if not self.allow_non_loopback and not is_loopback(self.host):
            raise ConfigError("Studio serves loopback addresses only")
        if not 0 < self.port < 65536:
            raise ConfigError("port must be between 1 and 65535")
        if self.public_origin is not None:
            parsed = urlsplit(self.public_origin)
            hostname = parsed.hostname or ""
            if (
                parsed.scheme != "https"
                or parsed.netloc != hostname
                or parsed.path
                or parsed.query
                or parsed.fragment
                or not _PUBLIC_DNS_NAME.fullmatch(hostname)
            ):
                raise ConfigError(
                    f"{PUBLIC_ORIGIN_VAR} must be a bare HTTPS origin, e.g. "
                    "https://studio.example.com (no path, port, or trailing slash)"
                )

    @classmethod
    def from_env(
        cls,
        environ: Mapping[str, str],
        *,
        data_root: str | None = None,
        port: int | None = None,
    ) -> StudioConfig:
        raw = data_root or environ.get(DATA_ROOT_VAR, "")
        if not raw:
            raise ConfigError(f"set {DATA_ROOT_VAR} or pass --data-root")
        resolved_port = port
        if resolved_port is None:
            raw_port = environ.get(PORT_VAR, "").strip()
            if raw_port:
                try:
                    resolved_port = int(raw_port)
                except ValueError as error:
                    raise ConfigError(f"{PORT_VAR} must be an integer") from error
            else:
                resolved_port = DEFAULT_PORT
        allow_bridge = environ.get(ALLOW_BRIDGE_BIND_VAR, "").strip().lower() in {
            "1",
            "true",
            "yes",
        }
        host = environ.get(HOST_VAR, "").strip() or DEFAULT_HOST
        return cls(
            data_root=Path(raw),
            host=host,
            port=resolved_port,
            keys=ProviderKeys.from_env(environ),
            public_origin=environ.get(PUBLIC_ORIGIN_VAR, "").strip() or None,
            allow_non_loopback=allow_bridge,
        )

    @property
    def database_path(self) -> Path:
        return self.data_root / "studio.sqlite3"

    @property
    def projects_root(self) -> Path:
        return self.data_root / "projects"

    @property
    def staging_root(self) -> Path:
        return self.data_root / "staging"

    @property
    def exports_root(self) -> Path:
        return self.data_root / "exports"

    @property
    def trash_root(self) -> Path:
        return self.data_root / "trash"

    def allowed_hosts(self) -> frozenset[str]:
        """`Host` header values a browser on this machine sends to the server."""
        names = ("127.0.0.1", "localhost", "[::1]")
        allowed = {*(f"{name}:{self.port}" for name in names), *names}
        if self.public_origin:
            allowed.add(urlsplit(self.public_origin).hostname or "")
        return frozenset(allowed)
