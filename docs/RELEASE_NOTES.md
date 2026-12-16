## v1.1.1

### New features

- Add in-memory HttpOnly cookie sessions (`ciallopa_session`) for the management UI, shared across browser tabs with configurable `[ui].session_idle_ttl` (default `12h`) and `[ui].session_max_ttl` (default `168h`), login failure rate limiting, and same-origin write checks. Explicit `X-Api-Key` and `Authorization: Bearer` headers continue to take precedence, and API forwarding still requires a client key header.

### Improvements

- Replace the management UI monochrome SVG mark and favicon with a pixel-art Murasame multi-size `favicon.ico` (16/32/48px) and crisp 64px `/ui/logo.png` asset (`image-rendering: pixelated`).
