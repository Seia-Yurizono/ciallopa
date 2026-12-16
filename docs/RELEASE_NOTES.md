## v1.0.6

### Improvements

- Scope filter candidates in the admin console's `筛选` popover (Overview and Requests) and Requests search suggestions to the active time window, showing only subscriptions, models, keys, and instances with traffic in that window rather than all retained history or idle configured entries.
- Keep already-selected filter values visible and checked with a `当前范围无记录` indicator after narrowing the time window so they can be unchecked directly from the popover.
- Support optional `from` and `to` millisecond bounds on `GET /usage/v1/scope-values?all=1` to return only labels seen within the requested time window.
