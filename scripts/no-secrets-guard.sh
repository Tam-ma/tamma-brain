#!/usr/bin/env bash
# Fails if tracked files contain personal paths or credential-shaped strings.
# The patterns are assembled from fragments so this script does not match itself.
set -euo pipefail

users_unix='/Us''ers/'
users_win='C:\\Us''ers\\'
patterns=(
  "${users_unix}[A-Za-z0-9._-]+"
  "${users_win}"
  'sk-''ant-'
  'sk-''proj-'
  'gh''p_[A-Za-z0-9]{20,}'
  'lin_''api_'
  '-----BEGIN (RSA |EC |OPENSSH )?PRIVATE ''KEY-----'
)

status=0
for p in "${patterns[@]}"; do
  if git grep -nIE -e "$p" -- . ':!Cargo.lock'; then
    echo "::error::forbidden pattern found: $p"
    status=1
  fi
done
if [ "$status" -eq 0 ]; then
  echo "no-secret / no-instance guard: clean"
fi
exit "$status"
