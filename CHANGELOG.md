# Changelog

## Unreleased

## v1.0.2

### New features

- Add systemd socket activation to `ciallopa serve`. When systemd sets `LISTEN_PID` and `LISTEN_FDS`, the server adopts a pre-bound TCP listener on file descriptor 3 so systemd can keep the port open for zero-downtime restarts.
