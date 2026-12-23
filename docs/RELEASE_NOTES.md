## v1.3.0

### Breaking changes

- Separate management users from runtime API keys: API keys now authenticate `/v1/*` and `/backend-api/*` forwarding routes exclusively and can no longer sign into `/ui` or call `/admin/v1/*` and `/usage/v1/*`. Management and usage routes now require a web UI session cookie and are mounted only when `ui.enabled = true`.
- Remove `[ui] allow_config_write`, `[ui] allow_reset_consume`, and API-key `admin = true` enforcement. Existing configuration files containing those fields continue to start with deprecation advisories, and write/reset-credit permissions are now governed directly by the signed-in user role (`root` / `admin`).
- Reject unknown fields and empty `allowed_accounts = []` entries in labeled `[[api_keys]]` tables so configuration typos fail closed instead of silently granting unrestricted access.

### Notable changes

- First-run management setup now creates a single `root` user directly in `/ui` (stored in a dedicated SQLite user database at `ui.users_path`, defaulting to `~/.ciallopa/users.db`). Use `ciallopa root-password [--username NAME]` (run as the service user, e.g. `sudo -u ciallopa HOME=/var/lib/ciallopa ...`) to initialize headless instances or recover a forgotten root password.
- **Downgrade warning**: `v1.2.4` and earlier silently ignore unknown fields in `[[api_keys]]`. Downgrading a config that uses `allowed_accounts` back to `v1.2.4` will silently treat restricted API keys as unrestricted; remove or isolate restricted keys before rolling back.

### New features

- Add a three-tier management user system (`root`, `admin`, `viewer`) with username/password authentication, browser and password-manager friendly forms (password policy: 12–256 characters across at least 3 of 4 character classes), one-time generated passwords for user creation and resets, immediate cross-session revocation on password change/reset/deletion/demotion, and full `root` invisibility to lower roles.
- Add per-API-key subscription allowlists (`allowed_accounts`) across HTTP forwarding, exempt routes (`/v1/models`, `wham/usage`), model catalog caching, quota share accounting, session affinity rebinding, and live WebSocket turns. Restricted keys never fall back outside their allowed subscriptions and surface missing or disabled selections in `/ui/keys`.
- Add `ciallopa root-password` CLI recovery/bootstrap and `ciallopa doctor` read-only user database health and unclaimed-root checks.

### Improvements

- Split the web console navigation into dedicated `/ui/keys` (`API Key`) and `/ui/users` (`用户`) views, restore `API Key` terminology across overview, requests, and subscriptions, and compute pool oversold warnings per subscription rather than globally across disjoint allowlists.
