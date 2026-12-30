# API Reference — Comic Sol Studio

All API routes are served under `/api` and return `Cache-Control: no-store` unless otherwise noted.
Every error uses a single envelope:

```json
{
  "error": {
    "code": "string",
    "message": "creator-facing summary",
    "hint": "optional next step or null",
    "details": ["optional validation details"]
  }
}
```

State-changing API requests (`POST`, `PUT`, `PATCH`, `DELETE`) require:
- Valid loopback or `COMICSOL_STUDIO_PUBLIC_ORIGIN` `Host` and `Origin` headers.
- Double-submit `X-CSRF-Token` matching the `comicsol_studio_csrf` cookie issued by `GET /api/session`.
- `X-Revision: <positive-int>` on project-mutating endpoints (returns `409 stale_revision` if disk state changed).
- Valid `comicsol_studio_login` session cookie whenever owner login is enabled (`401 login_required` otherwise).

## Health, Pages & Authentication

| Method | Path | Response |
| --- | --- | --- |
| `GET` | `/healthz` | `200` `{"status":"ok"}` |
| `GET` | `/` | `200` `text/html` landing page (`no-cache`) |
| `GET` | `/studio` | `307` -> `/studio/` (or `303 /login` if login enabled) |
| `GET` | `/studio/*` | `200` `text/html` console SPA shell (`no-store`) |
| `GET` | `/assets/*` | `200` / `304` static assets (`no-cache` + ETag) |
| `GET` | `/login` | `200` login form (or `303 /studio/` if already authenticated/disabled) |
| `POST` | `/login` | `303 /studio/` + `comicsol_studio_login` cookie (`400`/`401`/`403`/`413`/`429`) |
| `POST` | `/logout` | `303 /login`, revokes session and clears cookies |

## Session & Catalogs

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/api/session` | Issues CSRF token & cookie; returns engine version, providers, upload limits, layouts, check catalog, archive suffix |
| `GET` | `/api/engine` | Public engine facts (`engine`, `page`, `layouts`) |
| `GET` | `/api/starters` | Bundled engine starter catalog |

## Projects

| Method | Path | Headers / Body | Status |
| --- | --- | --- | --- |
| `GET` | `/api/projects` | — | `200` project summary list |
| `POST` | `/api/projects` | Optional `Idempotency-Key` UUID; `{starter}` or `{title, prompt, language?, mode?, pageCount?}` | `201` project snapshot |
| `POST` | `/api/projects/import` | Optional `Idempotency-Key`; multipart `archive` (<=512 MiB) | `201` project snapshot |
| `GET` | `/api/projects/{id}` | — | `200` project snapshot |
| `PATCH` | `/api/projects/{id}` | `X-Revision`; `{"title": "..."}` | `200` project snapshot |
| `DELETE` | `/api/projects/{id}` | — | `204` moves container to `trash/` |

## Planning, Rendering, Review, Export & Files

| Method | Path | Headers / Body | Status |
| --- | --- | --- | --- |
| `POST` | `/api/projects/{id}/plan/validate` | `{"plan": {...}}` | `200` `{"issues": [...]}` |
| `PUT` | `/api/projects/{id}/plan` | `X-Revision`; `{"plan": {...}}` | `200` project snapshot |
| `POST` | `/api/projects/{id}/plan/draft` | `X-Revision`; `{"provider": "..."}` | `202` run object |
| `POST` | `/api/projects/{id}/render/prepare` | `X-Revision` | `200` project snapshot |
| `POST` | `/api/projects/{id}/render/jobs/{jobId}/upload` | `X-Revision`; multipart `image` (<=40 MiB) | `200` project snapshot |
| `POST` | `/api/projects/{id}/render/jobs/{jobId}/render` | `X-Revision`; `{"provider": "..."}` | `202` run object |
| `POST` | `/api/projects/{id}/render/ready` | `X-Revision`; `{"provider": "..."}` | `202` run object |
| `POST` | `/api/projects/{id}/render/jobs/{jobId}/candidate/approve` | `X-Revision` | `200` project snapshot |
| `DELETE` | `/api/projects/{id}/render/jobs/{jobId}/candidate` | — | `200` project snapshot |
| `GET` | `/api/projects/{id}/render/jobs/{jobId}/candidate.png` | — | `200` `image/png` (`no-store`) |
| `GET` | `/api/projects/{id}/panels/{panelId}/review` | — | `200` panel review context |
| `POST` | `/api/projects/{id}/panels/{panelId}/review` | `X-Revision`; `{checks, assessments}` | `200` project snapshot |
| `POST` | `/api/projects/{id}/panels/{panelId}/review/auto` | `X-Revision`; `{"provider": "..."}` | `202` run object |
| `POST` | `/api/projects/{id}/pages/compose` | `X-Revision` | `200` project snapshot |
| `GET` | `/api/projects/{id}/pages/{number}/review` | — | `200` page review context |
| `POST` | `/api/projects/{id}/pages/{number}/review` | `X-Revision`; `{checks, balloons}` | `200` project snapshot |
| `POST` | `/api/projects/{id}/pages/{number}/review/auto` | `X-Revision`; `{"provider": "..."}` | `202` run object |
| `POST` | `/api/projects/{id}/finalize` | `X-Revision` | `200` project snapshot |
| `POST` | `/api/projects/{id}/exports/archive` | — | `200` `application/octet-stream` attachment |
| `GET` | `/api/projects/{id}/files/{*relative}` | `?download=0\|1`, `?r=<rev>` | `200` PNG / PDF / MD |
| `GET` | `/api/projects/{id}/thumb/{*relative}` | `?w=240\|480\|960` | `200` `image/webp` |
| `GET` | `/api/projects/{id}/runs/{runId}` | — | `200` run object |
| `GET` | `/api/projects/{id}/activity` | — | `200` `{"studio":[...],"engine":[...]}` |
| `GET` | `/api/projects/{id}/validation` | — | `200` `{"issues":[...]}` |
