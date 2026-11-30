#!/usr/bin/env bash
# Local relay v2 for end-to-end tests (room_1 task_16): relay/vrspi_relay.py on
# 127.0.0.1 with a stub owner instead of oauth2-proxy, a temp tunnel dir, and
# a browser-like /attach client. Run `scripts/dev-relay.sh --help`.
#
#   scripts/dev-relay.sh e2e                       # everything, self-contained
#   scripts/dev-relay.sh serve [--port 8790]       # relay in the foreground
#   scripts/dev-relay.sh attach [--device ID]      # check a session reaches a shell
set -euo pipefail
exec python3 "$(dirname "$0")/dev_relay.py" "$@"
