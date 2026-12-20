#!/usr/bin/env bash
# Fails if a tracked file holds an absolute home path or an email address, since this repository is
# public. Allowed:
#   - home paths of the placeholder users below (/home/x, /home/test) and globs (/Users/*);
#   - noreply addresses (noreply@..., ...@users.noreply.github.com);
#   - addresses already in SECURITY.md (the security contact, if it has one);
#   - addresses on reserved test domains (RFC 2606: .test, .example, .invalid, .localhost,
#     example.com/.net/.org);
#   - the `git@host` SSH user and URL userinfo (`https://user:token@host`), which are not people.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

placeholder_users='x|test'
# Split so this file does not match its own pattern.
home="(/home|/Use""rs)/[A-Za-z0-9_.-]+"

fail=0
report() {
  echo "check-public-text: $1" >&2
  fail=1
}

homes=$(git grep -nIE "$home" || true)
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  # Every home path on the line must be a placeholder: drop those, then look again.
  rest=$(sed -E "s#(/home|/Use""rs)/(${placeholder_users})([^A-Za-z0-9_.-]|\$)#\\3#g" <<<"${hit#*:*:}")
  if grep -qE "$home" <<<"$rest"; then
    report "absolute home path: $hit"
  fi
done <<<"$homes"

security_emails=$(grep -oE '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}' SECURITY.md || true)
# The character before the address is kept to tell URL userinfo (`:` or `/`) from an address.
emails=$(git grep -nIoE '(^|[^A-Za-z0-9._%+-])[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}' || true)
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  file=${hit%%:*}
  rest=${hit#*:}
  where="$file:${rest%%:*}"
  match=${rest#*:} # the character before the address, unless it starts the line, then the address
  case "$match" in
    :* | /*) continue ;; # URL userinfo
    [A-Za-z0-9._%+-]*) address=$match ;;
    *) address=${match:1} ;;
  esac
  local_part=${address%@*}
  domain=$(tr '[:upper:]' '[:lower:]' <<<"${address#*@}")
  case "$local_part" in git | noreply) continue ;; esac
  case "$domain" in
    users.noreply.github.com | *.test | *.example | *.invalid | *.localhost) continue ;;
    example.com | example.net | example.org) continue ;;
  esac
  if [ -n "$security_emails" ] && grep -qxF "$address" <<<"$security_emails"; then
    continue
  fi
  report "email address: $where: $address"
done <<<"$emails"

if [ "$fail" -ne 0 ]; then
  echo "check-public-text: use placeholders such as /home/x and noreply addresses" >&2
  exit 1
fi
