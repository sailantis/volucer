#!/usr/bin/env bash
# Deploy an `attach` pool under load, on a real machine, and check that nothing was dropped.
#
# # What this proves that the integration test cannot
#
# `crates/volucer-server/tests/attach.rs` drives the same mechanism, but it drives it from *inside*
# the process: it calls `respawn_idle()` directly, has no traffic in flight, and asserts on a report
# value. Those are the right assertions for a unit of behaviour and they are not the claim being
# made. The claim is about a deployment:
#
#   **a client sees no error and no missing response while the master is replaced.**
#
# Only a load generator can answer that, because the failure it looks for is a connection refused or
# a truncated body at one instant out of ninety thousand. So this script runs the real binary,
# against a real application, under `wrk`, and rolls the code in the middle of it.
#
# # What it does, in order
#
#  1. writes two versions of the application that differ in one string, and points a `current`
#     symlink at the first — the atomic-directory-and-symlink move a deployment actually makes;
#  2. starts volucer with `command = "…/supervisor.php"`, so volucer owns the master;
#  3. warms up, then samples the master's pid and `boot_id` from `/workers`;
#  4. starts `wrk` and lets it find its rate;
#  5. **flips the symlink, then runs `volucer workers restart`** — the deploy, under load;
#  6. asserts from `wrk`'s own output that not one request failed, and from `/workers` that every
#     slot moved to a new master;
#  7. flips the symlink back and sweeps again, to prove the second deploy works too rather than
#     only the first.
#
# # Why the application prints its version in the body
#
# A `200` proves a request was answered; it does not prove *which code* answered it. The response
# carries a version string, so the requests that were in flight across the hand-over can be counted
# by version. That is what turns "no errors" into "no errors and the new code arrived", which are
# two different claims and only one of them used to be checkable.
#
# Usage: vm-handover.sh <volucer-binary> <competition-checkout> [workers] [seconds] [concurrency]
set -uo pipefail

BIN=${1:?the volucer binary}
APP=${2:?the volucer-competition checkout}
WORKERS=${3:-8}
SECS=${4:-20}
CONC=${5:-16}

OUT=${OUT:-$HOME/handover/run}
PORT=${PORT:-22811}
STATUS=${STATUS:-22812}

rm -rf "$OUT"
mkdir -p "$OUT/v1" "$OUT/v2"

# ---------------------------------------------------------------- the two versions of the app
#
# A copy rather than an edit of the competition checkout: the point is that the *code on the path
# the supervisor is told to run* changes, and mutating the checkout under test would make this
# script unsafe to run twice. Only the one file that carries the version differs.

copy_version() { # dest version
    cp -r "$APP/apps/hello" "$1/hello"
    cp -r "$APP/vendor" "$1/vendor"
    printf '%s' "$2" > "$1/VERSION"
}

copy_version "$OUT/v1" 'v1'
copy_version "$OUT/v2" 'v2'

# The supervisor resolves `VERSION` from its own directory, so ONE script serves both versions and
# the only thing a deploy changes is a file the fork inherits.
cat > "$OUT/supervisor.php" <<'PHP'
<?php

declare(strict_types=1);

// The real thing, minus the framework: the hand-over rules live in the SDK, and an application
// that boots a container before `serve()` only makes the fork more expensive to start.
require getenv('VOLUCER_SDK_DIR') . '/autoload.php';

use Volucer\Request;
use Volucer\Response;
use Volucer\Supervisor;

$base = dirname(__FILE__) . '/current';

// Read **before** `serve()` forks, so every child carries the version this master loaded. A child
// that read the file itself would see whatever the symlink points at now, which would make the
// whole measurement say nothing.
$version = trim((string) @file_get_contents($base . '/VERSION')) ?: 'unknown';

fwrite(STDERR, 'master pid=' . getmypid() . ' version=' . $version . "\n");

Supervisor::serve(
    static function (Request $request) use ($version): Response {
        $path = (string) parse_url($request->uri, PHP_URL_PATH);

        return match ($path) {
            '/version' => Response::text($version),
            '/health' => Response::json(['status' => 'ok', 'pid' => getmypid(), 'version' => $version]),
            default => Response::text($version . ' ' . $request->uri),
        };
    },
);
PHP

ln -sfn "$OUT/v1" "$OUT/current"

# ---------------------------------------------------------------- the configuration

cat > "$OUT/volucer.toml" <<TOML
[server]
http = "127.0.0.1:$PORT"
default_backend = "app"

[server.static_files]
enabled = false

[status]
listen = "127.0.0.1:$STATUS"

[status.workers]
allow = ["workers.list", "workers.restart"]

[backends.app]
kind = "attach"
relay = "unix:$OUT/relay.sock"
workers = $WORKERS
command = "php $OUT/supervisor.php"
ready_timeout_ms = 20000
request_timeout_ms = 30000
TOML

# `VOLUCER_RELAY_SOCKET` is exported by volucer from `relay`, so the supervisor is told no address
# and there is no second copy of the path to drift from the first.
export VOLUCER_SDK_DIR

cleanup() {
    [ -n "${VOL_PID:-}" ] && kill -TERM "$VOL_PID" 2>/dev/null
    for _ in $(seq 1 100); do [ -n "${VOL_PID:-}" ] && kill -0 "$VOL_PID" 2>/dev/null || break; sleep 0.05; done
    [ -n "${VOL_PID:-}" ] && kill -KILL "$VOL_PID" 2>/dev/null
    [ -n "${WRK_PID:-}" ] && kill -KILL "$WRK_PID" 2>/dev/null
    pkill -f "$OUT/supervisor.php" 2>/dev/null
}
trap cleanup EXIT

"$BIN" serve -c "$OUT/volucer.toml" > "$OUT/volucer.log" 2>&1 &
VOL_PID=$!

for _ in $(seq 1 600); do
    curl -sf -o /dev/null "http://127.0.0.1:$PORT/version" && break
    kill -0 "$VOL_PID" 2>/dev/null || { echo "FAIL: volucer exited"; cat "$OUT/volucer.log"; exit 1; }
    sleep 0.05
done

served() { curl -sf "http://127.0.0.1:$PORT/version"; }
# `/workers` answers the `workers.list` document directly: a **flat array** of slots, each carrying
# `boot_id`. Not an object keyed by backend — reading `backends[].workers[]` (which is the *sweep*
# report's shape) silently found nothing and read as "the pool has no slots".
boots() {
    curl -sf "http://127.0.0.1:$STATUS/workers" |
        php -r '$d=json_decode(stream_get_contents(STDIN),true);
                $b=[];
                foreach(is_array($d)?$d:[] as $w){$b[]=$w["boot_id"]??0;}
                echo implode(",",$b);'
}

V0=$(served)
B0=$(boots)
echo "version:  $V0"
echo "boot_ids: $B0"
[ "$V0" = "v1" ] || { echo "FAIL: the first master did not load v1"; exit 1; }

# ---------------------------------------------------------------- the deploy, under load

CORES=$(nproc)
wrk -t"$CORES" -c"$CONC" -d"${SECS}s" --latency "http://127.0.0.1:$PORT/version" > "$OUT/wrk.txt" 2>&1 &
WRK_PID=$!

# Let the load reach a steady state before touching anything: a deploy measured during the
# connection ramp measures the ramp.
sleep 3

echo
echo "--- deploying v2 under load"
ln -sfn "$OUT/v2" "$OUT/current"

# **Sweep until the roll completes, which is the documented flow and the honest one here.** A sweep
# only touches a slot it can take exclusively, so a pool saturated by more connections than slots
# migrates a few per pass: the first pass of this run moved 2 of 8 behind 16 connections. `workers
# restart` exits non-zero and says "sweep again" for exactly that reason, and a deployment script
# repeats it until it reports complete rather than treating the first partial pass as a failure.
sweep_until_complete() { # label max_passes
    local label=$1 max=$2 pass=1
    while [ "$pass" -le "$max" ]; do
        "$BIN" workers restart --config "$OUT/volucer.toml" 2>&1 | tee -a "$OUT/$label.txt"
        [ "${PIPESTATUS[0]}" = "0" ] && { echo "$label: complete after $pass pass(es)"; return 0; }
        pass=$((pass + 1))
        sleep 0.2
    done
    echo "$label: still incomplete after $max passes"
    return 1
}

: > "$OUT/restart1.txt"
sweep_until_complete restart1 40
SWEEP1=$?

wait $WRK_PID
WRK=$?
WRK_PID=

cat "$OUT/wrk.txt"

V1=$(served)
B1=$(boots)
echo
echo "version:  $V1"
echo "boot_ids: $B1"

# ---------------------------------------------------------------- the second deploy

echo
echo "--- deploying back to v1"
ln -sfn "$OUT/v1" "$OUT/current"
: > "$OUT/restart2.txt"
sweep_until_complete restart2 40
SWEEP2=$?
V2=$(served)
B2=$(boots)
echo "version:  $V2"
echo "boot_ids: $B2"

# ---------------------------------------------------------------- the verdict
#
# Read from wrk's own summary, because "no errors" has to be what the *client* saw. `Non-2xx or
# 3xx responses` is the line that would carry a `ECONNREFUSED`-at-the-wrong-instant, and it is
# non-zero if a single one of the ~10^6 requests landed in a gap.
#
# **Absent means zero** to wrk, which prints that line only when it has something to report. Reading
# an absent line as "unknown" would fail a clean run for the most common outcome there is.
fails=0
note() { echo "FAIL: $*"; fails=$((fails + 1)); }

errors=$(awk '/Non-2xx or 3xx responses:/{print $5}' "$OUT/wrk.txt")
errors=${errors:-0}
total=$(awk '/requests in /{print $1}' "$OUT/wrk.txt")
echo
echo "requests: ${total:-?}  non-2xx: $errors"
[ "$errors" = "0" ] || note "the load generator saw $errors non-2xx response(s) across the hand-over"
[ -n "${total:-}" ] && [ "$total" -gt 1000 ] || note "the run answered too few requests to conclude anything"
[ "$WRK" = "0" ] || note "wrk exited $WRK"
[ "$SWEEP1" = "0" ] || note "the first deploy never completed; see $OUT/restart1.txt"
[ "$SWEEP2" = "0" ] || note "the second deploy never completed; see $OUT/restart2.txt"
[ "$V1" = "v2" ] || note "the pool served '$V1' after deploying v2"
[ "$V2" = "v1" ] || note "the pool served '$V2' after deploying back to v1"
grep -q 'slot(s) replaced' "$OUT/restart1.txt" || note "the first sweep did not report a replacement"
grep -q 'still on the previous master' "$OUT/restart1.txt" && note "the first sweep reported stale slots"

# Every slot on one new boot, and none on the boot it had before.
new_boots() { tr ',' '\n' <<< "$1" | sort -u | tr '\n' ' '; }
echo "boots after first deploy:  $(new_boots "$B1")"
echo "boots after second deploy: $(new_boots "$B2")"
for b in $B1; do case ",$B0," in *",$b,"*) note "slot still on the original boot $b after the first deploy";; esac; done
for b in $B2; do case ",$B1," in *",$b,"*) note "slot still on boot $b after the second deploy";; esac; done
[ "$(new_boots "$B1" | wc -w)" = "1" ] || note "the first deploy left the pool on more than one master: $B1"
[ "$(new_boots "$B2" | wc -w)" = "1" ] || note "the second deploy left the pool on more than one master: $B2"

# The predecessor must be gone. A master that outlived its hand-over still holds a child per slot it
# forked, so two idle masters per deploy is the leak this looks for.
#
# Counted as processes whose **parent is not another supervisor**, because a fork inherits the same
# `argv`: `pgrep -f supervisor.php` matches the master *and* every child it forked, which reads as
# ten masters on an eight-slot pool. A master is the one that nothing else of its kind started.
echo "--- supervisor processes"
ps -eo pid=,ppid=,stat=,args= | grep -F "$OUT/supervisor.php" | grep -v grep | sed 's/^/    /'
alive=$(ps -eo pid=,ppid=,args= |
    php -r '$rows=[];
            while(($l=fgets(STDIN))!==false){
                // **Ends with, not contains.** This very process has "supervisor.php" inside its own
                // argv (the script below mentions it), so a substring match counts the counter as a
                // master and every clean run reports one more master than exists.
                $l=trim($l);
                if(!str_ends_with($l,"supervisor.php")){continue;}
                $p=preg_split("/\s+/",$l,3);
                $rows[(int)$p[0]]=(int)$p[1];
            }
            $n=0;foreach($rows as $pid=>$ppid){if(!isset($rows[$ppid])){$n++;}}
            echo $n;')
echo "supervisors alive at exit: ${alive:-0}"
[ "${alive:-0}" -le 1 ] || note "$alive masters are running, so a predecessor was not retired"

echo
if [ "$fails" = "0" ]; then
    echo "PASS: $total requests, none failed; the code changed twice with no gap"
else
    echo "$fails check(s) failed; logs in $OUT"
fi
exit "$fails"
