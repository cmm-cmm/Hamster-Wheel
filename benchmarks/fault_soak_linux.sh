#!/bin/bash
# Fault-injection soak of a prefork PHP worker pool (Linux).
#
#   benchmarks/fault_soak_linux.sh SECONDS OUTDIR [HAMSTER_BIN]
#
# One server on 127.0.0.1:8080, four forked workers (`php.prefork = true`,
# request_timeout 1 s, max_requests 300, max_worker_age 20 s), and for SECONDS:
#   /hello       16 keep-alive connections, as fast as they go
#   /crash       one request every 10 s (the worker exits mid-request)
#   /delay 1.5 s one request a second (killed by the 1 s execution timeout)
#   a random forked worker killed with SIGKILL every 20 s, and the prefork
#   parent every 60 s.
# Every 5 s it samples the server's RSS, descriptors, threads, descendant
# processes, zombies and socket directories (samples.txt). After the load it
# sends five /hello requests, stops the server with SIGTERM and checks that no
# worker process or socket directory is left (after.txt). The question is
# whether the pool keeps serving through faults and stops clean; it is not a
# throughput benchmark. Set OHA to the oha binary if it is not on PATH.
set -u
D=$1; OUT=$2
REPO=$(cd "$(dirname "$0")/.." && pwd)
BIN=${3:-$REPO/target/release/hamster-wheel}
OHA=${OHA:-oha}
mkdir -p "$OUT"
CFG=$OUT/soak.toml
cat > "$CFG" <<TOML
[server]
listen = "127.0.0.1:8080"
[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]
[[hosts.locations]]
path = "/"
handler = "php_worker"
[hosts.locations.php]
executable = "$REPO/php/8.5/php"
script = "$REPO/fixtures/php-worker/worker.php"
workers = 4
queue_capacity = 64
request_timeout = 1
max_requests = 300
max_worker_age = 20
prefork = true
TOML
"$BIN" --config "$CFG" > "$OUT/server.log" 2>&1 & H=$!
for _ in $(seq 200); do curl -sf -o /dev/null http://127.0.0.1:8080/hello && break; sleep 0.1; done
descendants() { local q=$H all=""; while [ -n "$q" ]; do q=$(for x in $q; do pgrep -P "$x"; done); all="$all $q"; done; echo $all; }
dirs() { find "${TMPDIR:-/tmp}" -maxdepth 1 -name 'hamster-prefork-*' 2>/dev/null | wc -l; }
( while kill -0 $H 2>/dev/null; do
    d=$(descendants); z=0
    for p in $d; do [ "$(awk '{print $3}' /proc/$p/stat 2>/dev/null)" = Z ] && z=$((z+1)); done
    echo "$(date +%s) rss_kb=$(awk '/VmRSS/{print $2}' /proc/$H/status) fds=$(ls /proc/$H/fd | wc -l) threads=$(awk '/Threads/{print $2}' /proc/$H/status) procs=$(echo $d | wc -w) zombies=$z dirs=$(dirs)"
    sleep 5
  done ) > "$OUT/samples.txt" &
SAMPLER=$!
( t=0; while [ $t -lt "$D" ]; do sleep 20; t=$((t+20))
    parent=""
    for k in $(pgrep -P $H); do grep -qz HAMSTER_PREFORK=1 /proc/$k/environ 2>/dev/null && parent=$k; done
    [ -z "$parent" ] && continue
    w=$(pgrep -P "$parent" | shuf -n1)
    [ -n "$w" ] && kill -9 "$w" 2>/dev/null && echo "$(date +%s) killed worker $w"
    if [ $((t % 60)) -lt 20 ]; then kill -9 "$parent" 2>/dev/null && echo "$(date +%s) killed parent $parent"; fi
  done ) > "$OUT/chaos.txt" 2>&1 &
CHAOS=$!
"$OHA" -z "${D}s" -c 16 --no-tui http://127.0.0.1:8080/hello > "$OUT/hello.txt" 2>&1 & A=$!
"$OHA" -z "${D}s" -c 1 -q 0.1 --no-tui http://127.0.0.1:8080/crash > "$OUT/crash.txt" 2>&1 & B=$!
"$OHA" -z "${D}s" -c 2 -q 1 --no-tui "http://127.0.0.1:8080/delay?ms=1500" > "$OUT/delay.txt" 2>&1 & C=$!
wait $A $B $C; wait $CHAOS
sleep 6
{
  for _ in 1 2 3 4 5; do curl -s -o /dev/null -w "%{http_code} " http://127.0.0.1:8080/hello; done; echo
  echo "cooldowns=$(grep -c cooldown "$OUT/server.log") no_live_worker=$(grep -c 'has no live worker' "$OUT/server.log")"
} > "$OUT/after.txt"
kill -TERM $H; for _ in $(seq 100); do kill -0 $H 2>/dev/null || break; sleep 0.1; done
kill $SAMPLER 2>/dev/null; sleep 1
echo "server=$(kill -0 $H 2>/dev/null && echo running || echo stopped) workers_left=$(pgrep -f "$REPO/fixtures/php-worker/worker.php" | wc -l) dirs_left=$(dirs)" >> "$OUT/after.txt"
cat "$OUT/after.txt"
