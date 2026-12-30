# API Parity Matrix — Python Reference vs Rust Replacement

Every route discovered in `comicsol_studio/app.py` and `comicsol_studio/api.py` (41 total routes).

## Global Middleware & Headers

- **HostGuard (outermost)**: checks `Host` header (lowercased) against `allowed_hosts()` (`127.0.0.1`, `localhost`, `[::1]`, each with `:{port}`, plus `public_origin` hostname if configured). Rejects mismatches with `400 {"error":{"code":"invalid_host","message":"Studio only answers on its loopback address.","hint":null,"details":[]}}` and `Cache-Control: no-store`.
- **Security Headers (added to all accepted HTTP responses)**:
  - `Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' blob: data:; font-src 'self'; connect-src 'self'; worker-src 'self' blob:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`
  - `X-Content-Type-Options: nosniff`
  - `Referrer-Policy: no-referrer`
  - `X-Frame-Options: DENY`
  - `Cross-Origin-Opener-Policy: same-origin`
  - `Cross-Origin-Resource-Policy: same-origin`
  - `Permissions-Policy: camera=(), microphone=(), geolocation=()`
- **LoginGuard**: active when `login.sqlite3` has an `owner` row. Protects `/studio`, `/studio/*`, `/api`, `/api/*`, `/logout`. Unauthenticated API requests receive `401 {"error":{"code":"login_required","message":"Sign in to continue.","hint":null,"details":[]}}` with `Cache-Control: no-store`; unauthenticated page requests receive `303 Location: /login` with `Cache-Control: no-store`. Forces `Cache-Control: no-store` on all protected responses. Never trusts `X-Forwarded-For` or `Forwarded`.
- **Write Guard (`require_writer`)**: applies to all non-`GET`/`HEAD`/`OPTIONS` requests on `/api/*` and `/logout`. Checks `Origin` header (`403 cross_origin`) and double-submit HMAC-SHA256 `X-CSRF-Token` == `comicsol_studio_csrf` cookie (`403 csrf_failed`).

## Route Parity Table

| # | Method | Path | Headers / Query / Body | Success Status & Content-Type | Error Statuses | Cache-Control | Rust Verification |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | `GET` | `/healthz` | — | `200` `application/json` `{"status":"ok"}` | `400` host | default | VERIFIED |
| 2 | `GET` | `/` | — | `200` `text/html` (`web/index.html`) | `400` host | `no-cache` | VERIFIED |
| 3 | `GET` | `/studio` | — | `307` `Location: /studio/` | `303` login | `no-store` (if login) | VERIFIED |
| 4 | `GET` | `/studio/{*route}` | — | `200` `text/html` (`web/studio.html`) | `303` login | `no-store` | VERIFIED |
| 5 | `GET` | `/assets/{*path}` | `If-None-Match` optional | `200` / `304` MIME by ext | `404` | `no-cache` | VERIFIED |
| 6 | `GET` | `/login` | — | `200` `text/html` (sets HttpOnly CSRF cookie) or `303 /studio/` | `400` host | `no-store` | VERIFIED |
| 7 | `POST` | `/login` | `application/x-www-form-urlencoded` (<=16 KiB, `csrf`, `username`, `password`) | `303 /studio/` (sets HttpOnly `comicsol_studio_login`, deletes CSRF cookie) | `400`, `401`, `403`, `413`, `429` (`Retry-After: 300`) | `no-store` | VERIFIED |
| 8 | `POST` | `/logout` | `X-CSRF-Token` + CSRF cookie + Origin | `303 /login` (deletes login + CSRF cookies) | `401`, `403` | `no-store` | VERIFIED |
| 9 | `GET` | `/api/session` | — | `200` JSON + sets non-HttpOnly `comicsol_studio_csrf` | `401` | `no-store` | VERIFIED |
| 10 | `GET` | `/api/engine` | — | `200` JSON `{engine, page, layouts}` | `401` | `no-store` | VERIFIED |
| 11 | `GET` | `/api/starters` | — | `200` JSON starter array | `401` | `no-store` | VERIFIED |
| 12 | `GET` | `/api/projects` | — | `200` JSON project summary array | `401` | `no-store` | VERIFIED |
| 13 | `POST` | `/api/projects` | Optional `Idempotency-Key` (UUID), JSON body | `201` JSON project snapshot | `401`, `403`, `422` | `no-store` | VERIFIED |
| 14 | `POST` | `/api/projects/import` | Optional `Idempotency-Key`, multipart `archive` (<=512 MiB) | `201` JSON project snapshot | `401`, `403`, `422` | `no-store` | VERIFIED |
| 15 | `GET` | `/api/projects/{id}` | — | `200` JSON project snapshot | `401`, `404`, `410` | `no-store` | VERIFIED |
| 16 | `PATCH` | `/api/projects/{id}` | `X-Revision`, JSON `{"title":...}` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 17 | `DELETE` | `/api/projects/{id}` | — | `204` empty | `401`, `403`, `404`, `409` | `no-store` (if login) | VERIFIED |
| 18 | `POST` | `/api/projects/{id}/plan/validate` | JSON `{"plan": {...}}` | `200` JSON `{"issues": [...]}` | `401`, `403`, `404` | `no-store` | VERIFIED |
| 19 | `PUT` | `/api/projects/{id}/plan` | `X-Revision`, JSON `{"plan": {...}}` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 20 | `POST` | `/api/projects/{id}/plan/draft` | `X-Revision`, JSON `{"provider": "..."}` | `202` JSON run object | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 21 | `POST` | `/api/projects/{id}/render/prepare` | `X-Revision` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 22 | `POST` | `/api/projects/{id}/render/jobs/{job_id}/upload` | `X-Revision`, multipart `image` (<=40 MiB) | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 23 | `POST` | `/api/projects/{id}/render/jobs/{job_id}/render` | `X-Revision`, JSON `{"provider": "..."}` | `202` JSON run object | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 24 | `POST` | `/api/projects/{id}/render/ready` | `X-Revision`, JSON `{"provider": "..."}` | `202` JSON run object | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 25 | `POST` | `/api/projects/{id}/render/jobs/{job_id}/candidate/approve` | `X-Revision` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 26 | `DELETE` | `/api/projects/{id}/render/jobs/{job_id}/candidate` | — | `200` JSON project snapshot | `401`, `403`, `404` | `no-store` | VERIFIED |
| 27 | `GET` | `/api/projects/{id}/render/jobs/{job_id}/candidate.png` | — | `200` `image/png` | `401`, `404` | `no-store` | VERIFIED |
| 28 | `GET` | `/api/projects/{id}/panels/{panel_id}/review` | — | `200` JSON review context | `401`, `404`, `422` | `no-store` | VERIFIED |
| 29 | `POST` | `/api/projects/{id}/panels/{panel_id}/review` | `X-Revision`, JSON `{checks, assessments}` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 30 | `POST` | `/api/projects/{id}/panels/{panel_id}/review/auto` | `X-Revision`, JSON `{"provider": "..."}` | `202` JSON run object | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 31 | `POST` | `/api/projects/{id}/pages/compose` | `X-Revision` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 32 | `GET` | `/api/projects/{id}/pages/{number}/review` | — | `200` JSON page review context | `401`, `404`, `422` | `no-store` | VERIFIED |
| 33 | `POST` | `/api/projects/{id}/pages/{number}/review` | `X-Revision`, JSON `{checks, balloons}` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 34 | `POST` | `/api/projects/{id}/pages/{number}/review/auto` | `X-Revision`, JSON `{"provider": "..."}` | `202` JSON run object | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 35 | `POST` | `/api/projects/{id}/finalize` | `X-Revision` | `200` JSON project snapshot | `401`, `403`, `404`, `409`, `422` | `no-store` | VERIFIED |
| 36 | `POST` | `/api/projects/{id}/exports/archive` | — | `200` `application/octet-stream` + `Content-Disposition: attachment` | `401`, `403`, `404`, `422` | `no-store` | VERIFIED |
| 37 | `GET` | `/api/projects/{id}/files/{*relative}` | `?download=0\|1`, `?r=<int>` | `200` `image/png` \| `application/pdf` \| `text/markdown` | `401`, `404` | `no-store` (download), `private, max-age=31536000, immutable` (`?r=`), else `no-cache` | VERIFIED |
| 38 | `GET` | `/api/projects/{id}/thumb/{*relative}` | `?w=240\|480\|960` (default `480`) | `200` `image/webp` | `401`, `404`, `422` | `no-cache` | VERIFIED |
| 39 | `GET` | `/api/projects/{id}/runs/{run_id}` | — | `200` JSON run object | `401`, `404` | `no-store` | VERIFIED |
| 40 | `GET` | `/api/projects/{id}/activity` | — | `200` JSON `{"studio":[...],"engine":[...]}` | `401`, `404` | `no-store` | VERIFIED |
| 41 | `GET` | `/api/projects/{id}/validation` | — | `200` JSON `{"issues":[...]}` | `401`, `404` | `no-store` | VERIFIED |
