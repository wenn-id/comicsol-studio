# Security Policy — Comic Sol Studio

## Threat Model

Comic Sol Studio is a **single-creator** application designed for loopback execution
(`127.0.0.1:8766`) or private single-owner hosting behind HTTPS/Cloudflare Tunnel with
`COMICSOL_STUDIO_PUBLIC_ORIGIN` and owner authentication (`--set-login`).

## Enforced Security Controls

1. **Host & DNS-Rebinding Protection (`HostGuard`)**:
   - Every HTTP request is checked against the exact allowed loopback host list
     (`127.0.0.1`, `localhost`, `[::1]`, each with `:{port}`) plus the configured
     `COMICSOL_STUDIO_PUBLIC_ORIGIN` hostname.
   - Foreign `Host` headers receive `400 invalid_host` before routing or body parsing.
   - Non-loopback bind addresses (e.g., `0.0.0.0` in Docker bridge networking) require explicit
     opt-in (`COMICSOL_STUDIO_ALLOW_BRIDGE_BIND=1`).

2. **Authentication & Session Management (`LoginGuard`)**:
   - Credentials are stored in `<data_root>/login.sqlite3` (created with Unix mode `0600`) as
     PBKDF2-HMAC-SHA256 hashes (600,000 iterations, 16-byte random salt via `OsRng`, derived via
     `ring::pbkdf2`).
   - Session tokens are 256-bit CSPRNG URL-safe strings stored as SHA-256 hashes only; sessions
     expire after 7 days (max 32 retained sessions).
   - Login throttling enforces a global persistent budget of 10 attempts per 5 minutes (`429` +
     `Retry-After: 300`); forwarded proxy headers (`X-Forwarded-For`, `Forwarded`) are never trusted.
   - Cookies use `HttpOnly`, `SameSite=Strict`, `Path=/`, and `Secure` whenever `public_origin` is set.
   - Configuring `COMICSOL_STUDIO_PUBLIC_ORIGIN` fails closed unless owner credentials exist.

3. **CSRF & Origin Protection (`require_writer`)**:
   - Every state-changing request (`POST`, `PUT`, `PATCH`, `DELETE`) requires matching `Origin`
     (when present) and double-submit HMAC-SHA256 CSRF token (`X-CSRF-Token` == `comicsol_studio_csrf`
     cookie, verified with constant-time comparison via `subtle`).

4. **Security Response Headers**:
   - Strict `Content-Security-Policy` (`default-src 'self'`, `script-src 'self'`, `object-src 'none'`,
     `frame-ancestors 'none'`), `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
     `X-Frame-Options: DENY`, `Cross-Origin-Opener-Policy: same-origin`,
     `Cross-Origin-Resource-Policy: same-origin`, and `Permissions-Policy`.

5. **Containment & Resource Bounds**:
   - All project file reads enforce `engine::contained` (rejects `..`, backslashes, drive letters,
     symlinks, Windows reparse points, and root escapes) and servable prefix/extension allowlists.
   - Upload limits: 40 MiB / 64M pixels for images (PNG/JPEG/WEBP allowlist), 512 MiB for archives,
     16 KiB for login forms, 2 MiB for native engine NDJSON frames.
   - Native engine processes are spawned directly via `Command::new` (never a shell), with immediate
     transport discard on framing violations.
   - Provider API keys are redacted in `Debug` output and never sent to the browser.

## Reporting a Vulnerability

Do not open public issues for security vulnerabilities. Report issues privately to the repository
maintainer via GitHub Security Advisories on `wenn-id/comicsol-studio`.
