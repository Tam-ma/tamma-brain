#!/bin/bash
# Installs the 30-day log retention on this host (idempotent, as root). Used
# by node cloud-init, the Compose deploy workflow and operators on existing
# nodes. See docs/HETZNER-DEPLOYMENT.md, "Log retention (30 days)".
set -euo pipefail
cd "$(dirname "$0")"
install -D -m 0755 tamma-log-retention.sh /usr/local/sbin/tamma-log-retention
install -D -m 0644 tamma-log-retention.service /etc/systemd/system/tamma-log-retention.service
install -D -m 0644 tamma-log-retention.timer /etc/systemd/system/tamma-log-retention.timer
install -D -m 0644 journald-retention.conf /etc/systemd/journald.conf.d/50-tamma-retention.conf
install -D -m 0644 logrotate-wtmp /etc/logrotate.d/wtmp
install -D -m 0644 logrotate-btmp /etc/logrotate.d/btmp
# rsyslog copies the journal to /var/log/{syslog,auth.log,...} rotated weekly
# x4 (~35 days). The journal is the only node log store.
systemctl disable --now rsyslog.service syslog.socket >/dev/null 2>&1 || true
rm -f /var/log/syslog* /var/log/auth.log* /var/log/kern.log* /var/log/mail.log* /var/log/user.log*
systemctl daemon-reload
systemctl restart systemd-journald
systemctl enable --now tamma-log-retention.timer
systemctl start --no-block tamma-log-retention.service
echo "tamma-log-retention installed"
