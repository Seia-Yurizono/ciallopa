## v1.1.0

### Breaking changes

- Remove the legacy Responses-backed image generation wrapper and `images.main_model` configuration option; `/v1/images/{generations,edits}` and `/backend-api/codex/images/{generations,edits}` now accept only native Codex JSON `POST` image requests. Existing configurations containing `images.main_model` are still accepted silently on reload.

### Notable changes

- Upgrade the usage database automatically to schema v26 to store integer image modality token breakdowns while preserving existing request logs, hourly rollups, cycle estimates, and reset credits.
- Setting `images.enabled = false` (including hot reload from the Settings page) now disables all native image endpoints and `/backend-api/codex/images/*` or `/api/codex/images/*` passthrough paths immediately with HTTP `404`.

### New features

- Add native Codex JSON `POST` forwarding for `/v1/images/generations`, `/v1/images/edits`, `/backend-api/codex/images/generations`, and `/backend-api/codex/images/edits` with zero-allocation response observation, image-specific `429` cooldown isolation (`image_gen` / `imagegen_premium`), read-only session affinity, and built-in `gpt-image-2` modality billing and pricing.
- Add image token breakdowns in the Requests detail drawer (`image_usage` on usage record rows), read-only built-in image pricing in Settings (`builtin_image` on `GET /admin/v1/prices`), and dedicated image cooldown status and manual cooldown clearing in Subscriptions (`image_cooling_until_ms` on `GET /admin/v1/accounts`).

### Improvements

- Exclude prewarm requests by default in the Requests view and invert the filter toggle to `含预热` (`include_prewarm=1`), keeping Overview drill-down links aligned.
- Exclude built-in image-priced models from the unpriced model list, distinguish partially unpriced groups (`N 条未定价`) from unpriced models in Overview, hide non-applicable output speed on image requests, and add Chinese labels for upstream image client error codes.
