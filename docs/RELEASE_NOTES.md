## v1.1.3

### Improvements

- Extend `GET /admin/v1/keys/status` with a top-level `pool` summary (routable and live-cycle counts, long-window remaining range, earliest reset time, and total assigned share with `oversold` status), per-key `share_anchors` (`unlock`, `keep10`, `keep5`, `fill`), per-account `headroom_pct`, and read-only preview queries (`?label=<L>&share=<1-100|none>`).
- Add subscription pool remaining headroom, earliest reset time, and total assigned share (with an oversold indicator above 100%) to the Users page header.
- Add server-computed quick-share buttons, live read-only headroom preview, and clearer hints distinguishing `100%` (stops at full window without spending purchased credits) from empty (unlimited) and noting that saved shares persist across cycle resets in the quota edit popup.
