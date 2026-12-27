set -euo pipefail

docker build --label "org.opencontainers.image.revision=$GITHUB_SHA" -t timetablebot:check .
test "$(docker image inspect --format '{{.Config.User}}' timetablebot:check)" = 10001:10001
volume=$(docker volume create)
fixture=$(mktemp)
trap 'rm -f "$fixture"
docker volume rm "$volume"' EXIT
iconv -f UTF-8 -t WINDOWS-1251 integration/lessons.csv > "$fixture"
chmod 644 "$fixture"
run() {
  docker run --rm --network none --read-only -v "$volume:/data" \
    -v "$fixture:/input.csv:ro" timetablebot:check "$@"
}
run
run import fixture-1 6 /input.csv
run week group А101 current 2024-02-07 | grep -F 'Петров'
