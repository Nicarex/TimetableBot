#!/bin/bash
# Called by refresh.py with the version of a frozen SQLite snapshot.
set -euo pipefail
version=$1
[[ $version =~ ^[0-9]+$ ]]
root=/opt/nomad/timebot-rust
cd "$root"
image=$(cat ops/python-image)
work=$(mktemp -d "$root/staging/.render-XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
chown 10001:10001 "$work"
docker run --rm --network none --read-only --tmpfs /tmp:rw,noexec,size=512m \
    --cap-drop=ALL --user 10001:10001 --security-opt no-new-privileges \
    -v "$root/ops/released-bot:/bot:ro" -v "$root/source/calendars_list.db:/registry.db:ro" \
    -v "$root/staging/schedule.db:/schedule.db:ro" -v "$work:/render" \
    -v "$root/ops/code:/code:ro" -v "$root/published:/previous:ro" \
    -w /code --entrypoint python "$image" -B -m ops.calendars --binary /bot \
    /schedule.db /registry.db /previous /render/out
mv -T "$work/out" "$root/staging/refresh-$version"
