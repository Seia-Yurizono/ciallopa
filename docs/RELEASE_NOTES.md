## v1.0.3

### Improvements

- Use consistent Chinese terminology across the admin console and simplify the copy in Settings and the model catalog.
- Align numeric columns and use a consistent remaining-quota scale and color scheme.
- Review and apply filter changes together in both the `筛选` and `请求条件` popovers.
- Enable or disable subscriptions immediately and show re-login alerts above cooldown notices.
- Show newly created API keys once in a dialog that requires explicit acknowledgment before closing.
- Explore charts with the keyboard and see dates at midnight on hourly timelines that span multiple days.
- Improve light and dark theme contrast and make console layouts adapt more smoothly to narrow screens.

### Bug fixes

- Request rows show dates when the list includes requests from other days.
- Request latency bars stay proportional to total duration when TTFT is missing.
- Destructive confirmation dialogs without a required text entry focus Cancel by default.
- Requests and Users table headers stay visible when scrolling long lists on desktop.
- Subscription 30-day sparklines display their full height.
- Request problem tabs fit a 390 px screen without horizontal overflow.
