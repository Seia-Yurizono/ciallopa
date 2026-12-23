#!/usr/bin/env bash
# Smoke test of the .deb on a systemd host (used as-is by .github/workflows/release.yml): the
# first-run flow (postinst hints, the unit waiting for a config, `init`, the root login and
# root-password guards, the management root user), then the service: health, a settings write
# from a management session, systemd reload, remove and purge.
#   scripts/deb-smoke.sh dist/ciallopa_<version>-1_amd64.deb     (needs sudo, curl, jq)
set -euxo pipefail

DEB=$(realpath "${1:?usage: deb-smoke.sh <package.deb>}")
CFG=/etc/ciallopa/config.toml
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

sudo apt-get install -y -qq "$DEB" 2>&1 | tee apt.log
grep -q 'sudo ciallopa -c /etc/ciallopa/config.toml init' apt.log
sudo stat -c '%U:%G %a %n' /etc/ciallopa /var/lib/ciallopa
# No config yet: the unit stays inactive and the service user sees the init hint.
sudo systemctl start ciallopa
test "$(systemctl is-active ciallopa || true)" = inactive
if sudo -u ciallopa ciallopa -c "$CFG" 2>err; then exit 1; fi
grep -q "Create a config with ciallopa -c $CFG init" err
# An unprivileged user cannot create the service configuration.
if ciallopa -c "$CFG" init 2>err; then exit 1; fi
grep -qi 'permission denied' err

sudo ciallopa -c "$CFG" init | tee init.out >/dev/null
KEY=$(grep -oE 'sk-cpa-[0-9a-f]{48}' init.out | sed -n '1p')
test -n "$KEY"
grep -q "Created $CFG" init.out
test "$(sudo stat -c '%U:%G %a' "$CFG")" = "ciallopa:ciallopa 600"
if sudo ciallopa -c "$CFG" init 2>err; then exit 1; fi
grep -q 'already exists; not overwritten' err
# The service config must remain private.
if ciallopa -c "$CFG" login 2>err; then exit 1; fi
grep -qi "cannot read $CFG: permission denied" err
# login as root is refused with the right command; as the service user it names the auth dir
# first (the unreachable issuer stops it before any device-code request).
if sudo ciallopa -c "$CFG" login 2>err; then exit 1; fi
grep -q 'sudo -u ciallopa HOME=/var/lib/ciallopa ciallopa -c /etc/ciallopa/config.toml login' err
if sudo -u ciallopa HOME=/var/lib/ciallopa CIALLOPA_OAUTH_ISSUER=http://127.0.0.1:9 \
    ciallopa -c "$CFG" login 2>&1 < /dev/null | tee login.out; then exit 1; fi
grep -q 'Accounts are saved to /var/lib/ciallopa/.ciallopa/auths' login.out

# root-password as OS root is refused: users.db would be owned by root, unreadable for the service.
if sudo ciallopa -c "$CFG" root-password 2>err; then exit 1; fi
grep -q 'sudo -u ciallopa HOME=/var/lib/ciallopa ciallopa -c /etc/ciallopa/config.toml root-password' err
sudo test ! -e /var/lib/ciallopa/.ciallopa/users.db
# As the service user it creates the root user in the service's private users.db. The generated
# password stays out of the trace.
set +x
sudo -u ciallopa HOME=/var/lib/ciallopa ciallopa -c "$CFG" root-password > root.out
ROOT_USER=$(sed -n 's/^Root user: //p' root.out)
ROOT_PW=$(sed -n 's/^Password: *//p' root.out)
test -n "$ROOT_USER" && test -n "$ROOT_PW"
jq -n --arg u "$ROOT_USER" --arg p "$ROOT_PW" '{username: $u, password: $p}' > login.json
rm root.out
set -x
test "$(sudo stat -c '%U:%G %a' /var/lib/ciallopa/.ciallopa/users.db)" = "ciallopa:ciallopa 600"

# Test port, edited in place (owner and mode kept).
sudo sh -c "sed -e 's/^listen = \"127.0.0.1:8317\"/listen = \"127.0.0.1:18317\"/' $CFG > $CFG.new &&
    cat $CFG.new > $CFG && rm $CFG.new"
sudo systemctl start ciallopa
for _ in $(seq 20); do curl -fsS http://127.0.0.1:18317/healthz && break; sleep 0.5; done
curl -fsS http://127.0.0.1:18317/healthz
systemctl is-active ciallopa
# API keys do not reach the management API; a root session does.
test "$(curl -s -o /dev/null -w '%{http_code}' -H "X-Api-Key: $KEY" http://127.0.0.1:18317/admin/v1/config)" = 401
curl -fsS -c cookies -H 'Content-Type: application/json' --data-binary @login.json \
    http://127.0.0.1:18317/admin/v1/session/login | jq -e '.state == "ready" and .user.role == "root"'
# Settings write from the management API (temp file + rename in /etc/ciallopa).
version=$(curl -fsS -b cookies http://127.0.0.1:18317/admin/v1/config | jq -r .version)
curl -fsS -X PUT -b cookies -H "If-Match: \"$version\"" -H 'Content-Type: application/json' \
    -d '{"changes":{"routing.strategy":"fill-first"}}' http://127.0.0.1:18317/admin/v1/config
sudo grep -q '^strategy = "fill-first"' "$CFG"
test "$(sudo stat -c '%U %a' "$CFG")" = "ciallopa 600"
# The unit delivers SIGHUP; wait for the application to confirm the asynchronous reload.
service_pid=$(systemctl show ciallopa --property MainPID --value)
sudo systemctl reload ciallopa
for _ in $(seq 20); do
    curl -fsS -b cookies http://127.0.0.1:18317/admin/v1/config > config.json
    if jq -e '.last_reload.source == "sighup" and .last_reload.ok' config.json; then break; fi
    sleep 0.5
done
jq -e '.last_reload.source == "sighup" and .last_reload.ok' config.json
test "$(systemctl show ciallopa --property MainPID --value)" = "$service_pid"
sudo systemctl stop ciallopa
sudo journalctl -u ciallopa --no-pager | tail -n 20
sudo journalctl -u ciallopa --no-pager | grep 'no accounts yet' >/dev/null
# Files the service created are private to it (UMask=0077).
test -z "$(sudo find /var/lib/ciallopa -perm /077 ! -path /var/lib/ciallopa)"

# remove keeps configuration and data; purge removes package data and keeps its owner.
sudo apt-get remove -y -qq ciallopa
sudo test -f "$CFG"
sudo test -d /var/lib/ciallopa
sudo apt-get purge -y -qq ciallopa
test ! -e /etc/ciallopa
test ! -e /var/lib/ciallopa
getent passwd ciallopa
getent group ciallopa
echo "deb smoke test passed"
