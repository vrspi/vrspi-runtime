#!/usr/bin/env bash
# Every site on this box shares one nginx.conf, so a reload is verified across
# all of them, not just the one being added.
set -u
fail=0
for host in vrspi.com auth.vrspi.com console.vrspi.com guess.vrspi.com \
            pharmacy.vrspi.com ceo.vrspi.com zelionn.com; do
  code=$(curl -s -o /dev/null -m 15 -w '%{http_code}' "https://$host/" || echo "ERR")
  case "$code" in
    200|301|302|303|307|308) status=ok ;;
    *) status="CHECK"; fail=1 ;;
  esac
  printf '  %-22s %-6s %s\n' "$host" "$code" "$status"
done
exit $fail
