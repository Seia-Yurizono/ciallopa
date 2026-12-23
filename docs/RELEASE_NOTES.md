## v1.2.4

### Improvements

- Rebuild the web management UI (`/ui`) on a unified design system across desktop, tablet, and mobile viewports in light and dark themes, introducing semantic verdict headers, latency and token breakdown bars, grouped detail sections, aligned mobile metric grids, and fixed-chevron navigation rows.
- Add an `更新凭据` action in subscription rows and drawers to replace credentials for a specific subscription while rejecting mismatched accounts, persist subscription and user drawers in URL state for browser back navigation, and prompt before discarding unsaved form drafts.
- Center the desktop manual external-credit dialog, refine tablet column sizing, and avoid duplicating partial-model cooldown badges when an entire subscription is cooling down.

### Bug fixes

- Overview quota summary now excludes manually disabled subscriptions while surfacing accounts that require re-login or are cooling down first, instead of hiding re-login-required accounts behind the `disabled` flag.
