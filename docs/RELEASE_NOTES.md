## v1.0.4

### Bug fixes

- WebSocket usage logs, hourly rollups, and quota estimates now record incremental turns such as `response.append` (and other billable terminal turns) consistently with per-key cycle-share attribution, while keeping silent control frames out of request logs.
