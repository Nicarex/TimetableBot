#!/bin/bash
set -Eeuo pipefail
umask 077
export NOMAD_ADDR=https://localhost:4646 NOMAD_CACERT=/opt/nomad/data/nomad-ca.pem NOMAD_CLIENT_CERT=/opt/nomad/data/cli.pem NOMAD_CLIENT_KEY=/opt/nomad/data/cli-key.pem
set +x; NOMAD_TOKEN=$(tr -d '\r\n' </root/nomad-token); export NOMAD_TOKEN; test -n "$NOMAD_TOKEN" || exit 1
r=/opt/nomad/timebot-rust
cd "$r"
[[ $(cat ops/state) == live ]] || exit 0
if [[ ${1:-} == links ]]; then exec /usr/bin/python3 -I ops/calendar_links.py; fi
exec 9>ops/calendar.lock
flock 9
exec /usr/bin/python3 -I ops/refresh.py --publish
