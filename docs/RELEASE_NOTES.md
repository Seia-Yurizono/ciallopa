## v1.4.0

### Improvements

- Refine web management UI (`/ui`) typography and spacing across light and dark themes: standardize font sizes, weights, and line heights, match monospace x-height with slashed zeros for identifiers and paths while using tabular numerals for status codes, align KPI/directory-head baselines and request/quota columns, balance heading wrapping, and keep light-theme text at full stroke weight on macOS.
- Group dependent settings visually under their controlling switches without redundant inner dividers, display localized option labels and units for read-only settings and change reviews, prevent model names on `/ui/system` from breaking mid-identifier, and keep the overview trend header layout stable when switching metrics.
- Reflow `/ui/users` rows on mobile viewports into a stacked two-line layout, move the API key subscription allowlist beneath key names on narrow tablet viewports so columns remain readable, and enlarge touch targets for compact links, switches, and mobile key counters.

### Bug fixes

- Info popovers (`ⓘ`) opened inside subscription, request, or API key drawers no longer inherit the outer drawer's header and body layout styles.
- Long unbroken labels (such as long subscription email addresses) in key-value rows and info popovers now wrap cleanly instead of colliding with adjacent values.
- Directory headers without a search input no longer insert a stray line break on mid-width viewports, upload result notices in `/ui/accounts` stack skipped-file details vertically, and empty trend charts now render only the zero baseline instead of fractional ticks.
