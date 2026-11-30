#!/usr/bin/env bash
# Self-contained single OpenSearch node for ppl-hegel, under ./node (gitignored).
#
#   ./node.sh setup     download OpenSearch (min distribution) + job-scheduler, write config
#   ./node.sh plugin    build the SQL plugin from the ./sql submodule and (re)install it
#   ./node.sh start | stop | restart | status
#
# Env: OS_VERSION (default 3.10.0-SNAPSHOT), PORT (default 9277; transport = PORT+100).
# The installed plugin's commit is written to node/commit and picked up by the tests as PPL_COMMIT.
set -euo pipefail
cd "$(dirname "$0")"

OS_VERSION=${OS_VERSION:-3.10.0-SNAPSHOT}
PORT=${PORT:-9277}
N=$PWD/node
OS_URL=https://artifacts.opensearch.org/snapshots/core/opensearch/$OS_VERSION/opensearch-min-$OS_VERSION-linux-x64-latest.tar.gz
# Plugin versions have a 4th component: 3.10.0-SNAPSHOT -> 3.10.0.0-SNAPSHOT
PLUGIN_VERSION=${OS_VERSION/-SNAPSHOT/.0-SNAPSHOT}
JS_MAVEN=https://ci.opensearch.org/ci/dbc/snapshots/maven/org/opensearch/plugin/opensearch-job-scheduler/$PLUGIN_VERSION

up() { curl -s -m2 "localhost:$PORT" >/dev/null 2>&1; }

setup() {
  rm -rf "$N" && mkdir -p "$N/os" "$N/data" "$N/logs" "$N/dl"
  echo "downloading $OS_URL"
  curl -fsSL "$OS_URL" -o "$N/dl/opensearch.tar.gz"
  tar -xzf "$N/dl/opensearch.tar.gz" -C "$N/os" --strip-components=1
  # Snapshot artifacts are timestamped; take the latest zip listed in maven-metadata.xml.
  local ts
  ts=$(curl -fsSL "$JS_MAVEN/maven-metadata.xml" | grep -A1 '<extension>zip</extension>' | grep -oE '<value>[^<]+' | head -1 | cut -c8-)
  echo "downloading job-scheduler $ts"
  curl -fsSL "$JS_MAVEN/opensearch-job-scheduler-$ts.zip" -o "$N/dl/job-scheduler.zip"
  "$N/os/bin/opensearch-plugin" install --batch "file://$N/dl/job-scheduler.zip"
  cat > "$N/os/config/opensearch.yml" <<EOF
cluster.name: ppl-hegel
node.name: ppl-hegel-0
path.data: $N/data
path.logs: $N/logs
network.host: 127.0.0.1
http.port: $PORT
transport.port: $((PORT + 100))
discovery.type: single-node
# The generator pushes down many structurally distinct scripts; the default 75/5m trips the
# script circuit breaker and every later pushdown 500s, which pollutes surveys.
script.max_compilations_rate: 100000/1m
plugins.query.datasources.encryption.masterkey: "0123456789abcdef01234567"
EOF
  { echo "os_url=$OS_URL"; echo "job_scheduler=$ts"; date -u +downloaded=%FT%TZ; } > "$N/versions"
  echo "setup done; next: ./node.sh plugin && ./node.sh start"
}

plugin() {
  [ -d sql/plugin ] || git submodule update --init sql
  # OpenSearch's GlobalBuildInfoPlugin treats a `.git` file as a worktree and reads `commondir`,
  # which submodule gitdirs don't have; "." (the gitdir itself) satisfies it and git ignores it.
  local gd
  gd=$(git -C sql rev-parse --absolute-git-dir)
  [ -f "$gd/commondir" ] || echo . > "$gd/commondir"
  (cd sql && ./gradlew -q :opensearch-sql-plugin:bundlePlugin -x test -x javadoc)
  local zip
  zip=$(ls sql/plugin/build/distributions/opensearch-sql-*.zip | head -1)
  if up; then stop; fi
  "$N/os/bin/opensearch-plugin" remove opensearch-sql >/dev/null 2>&1 || true
  "$N/os/bin/opensearch-plugin" install --batch "file://$PWD/$zip"
  git -C sql rev-parse --short=9 HEAD > "$N/commit"
  echo "installed sql plugin @$(cat "$N/commit")"
}

start() {
  up && { echo "already up on :$PORT"; return; }
  "$N/os/bin/opensearch" -d -p "$N/pid" >/dev/null 2>"$N/logs/start.err" || { cat "$N/logs/start.err" >&2; exit 1; }
  until curl -s -m2 "localhost:$PORT/_cluster/health?wait_for_status=yellow" >/dev/null 2>&1; do
    # `opensearch -d` already fails on bootstrap errors; this catches a node dying after daemonizing.
    if [ -f "$N/pid" ] && ! kill -0 "$(cat "$N/pid")" 2>/dev/null; then echo "node exited; see $N/logs/ppl-hegel.log" >&2; exit 1; fi
    sleep 2
  done
  echo "up on :$PORT (sql plugin @$(cat "$N/commit" 2>/dev/null || echo none))"
}

stop() {
  [ -f "$N/pid" ] && kill "$(cat "$N/pid")" 2>/dev/null || true
  while up; do sleep 1; done
  sleep 2 # let the process release the data dir lock
}

status() {
  if up; then curl -s "localhost:$PORT" | grep -E '"(name|number)"'; else echo down; fi
  cat "$N/versions" "$N/commit" 2>/dev/null || true
}

case "${1:-}" in
  setup) setup ;;
  plugin) plugin ;;
  start) start ;;
  stop) stop ;;
  restart) stop; start ;;
  status) status ;;
  *) sed -n '2,10p' "$0"; exit 1 ;;
esac
