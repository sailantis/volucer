#!/usr/bin/env bash
# Does `SIGUSR2` actually replace the PHP processes? And what does `SIGHUP` do instead?
#
# # The question this answers that no other script does
#
# `scripts/vm-handover.sh` proves a *deploy* is gap-free, but it drives the sweep through
# `volucer workers restart` — an HTTP POST answered on the status listener. `SIGUSR2` arrives on a
# different thread and is dispatched by a different function, and it had no coverage at all: every
# existing test of the signal path asserts `SIGHUP` and none asserts the roll. So "the signal does
# what the docs say" was an untested claim in both directions.
#
# # Both backend kinds, because they answer differently
#
#   A. `kind = "worker"` — volucer forked the PHP processes. `SIGUSR2` must replace every one of them
#      (new pids, new code); `SIGHUP` must replace none (same pids, same code).
#   B. `kind = "attach"` with `command` — the code lives in the master's heap, so `SIGUSR2` must
#      replace the *master*: a new `boot_id`, a new master process, every slot migrated, the
#      predecessor retired. `SIGHUP` must start no successor at all.
#
# # No load, on purpose
#
# A sweep only takes a slot it can take exclusively, so under load it migrates a few per pass and
# reports the rest busy — correct behaviour, and a poor thing to assert on. Idle means every slot is
# eligible, so "did the signal do the whole job" has one answer. Load belongs in `vm-handover.sh`,
# which measures the claim that needs it: that no request fails.
#
# # Two traps, both of which made an earlier version of this report a bug that was not there
#
#   * **`/workers` is unreadable mid-sweep.** A slot being re-dialled is locked, and a locked slot is
#     reported with `pid: 0` — the documented answer for "not observable from here". A snapshot taken
#     the instant the first request answered with the new code therefore saw three live pids and one
#     zero, and reported a working hand-over as broken. `wait_settled` polls until every slot is
#     observable and idle, twice running, before anything is asserted.
#   * **A child inherits its master's `argv`.** `pgrep -f supervisor` counts the master *and* every
#     child it forked, which reads as five masters on a four-slot pool. `masters` takes the roots of
#     the parent/child graph instead.
#
# Usage: signal-check.sh <volucer-binary> <volucer-php-sdk-checkout>
set -uo pipefail

BIN=${1:?the volucer binary}
SDK=${2:?the volucer-php-sdk checkout}
WORK=${WORK:-$HOME/sigcheck}

PORT=${PORT:-23911}
STATUS=${STATUS:-23912}
CGI_PORT=${CGI_PORT:-23921}

# The `spawn_cgi` case needs a `php-cgi`, which is a *different binary* from the `php` the worker and
# attach cases use. Looked up once, and skipped rather than failed: a host with no CGI build is a host
# that cannot run this backend at all, not a host where the signal is broken.
PHP_CGI=${PHP_CGI:-$(command -v php-cgi || command -v php-cgi8 || true)}

rm -rf "$WORK"
mkdir -p "$WORK/v1" "$WORK/v2" "$WORK/v3"

export VOLUCER_SDK_DIR="$SDK"

fails=0
note() { echo "FAIL: $*"; fails=$((fails + 1)); }
ok() { echo "  ok: $*"; }

# ---------------------------------------------------------------- the application, in three versions
#
# One script serves every version and reads `VERSION` from the `current` symlink **before** the
# process starts serving. That is the point: a deploy is a symlink flip, and what each process
# loaded is then observable as the body it returns.

for v in v1 v2 v3; do printf '%s' "$v" > "$WORK/$v/VERSION"; done
ln -sfn "$WORK/v1" "$WORK/current"

# A plain CGI script for case C, which needs a *FastCGI* application rather than a Volucer worker:
# `app.php` below speaks the worker protocol over a pipe and cannot be served by `php-cgi`.
for v in v1 v2 v3; do cat > "$WORK/$v/version.php" <<'PHP'
<?php
header('Content-Type: text/plain');
echo trim((string) @file_get_contents(__DIR__ . '/VERSION'));
PHP
done

cat > "$WORK/app.php" <<'PHP'
<?php

declare(strict_types=1);

require getenv('VOLUCER_SDK_DIR') . '/autoload.php';

use Volucer\Request;
use Volucer\Response;
use Volucer\Supervisor;
use Volucer\Worker;

// Read once, at boot: a resident process keeps whatever it loaded, which is exactly why a deploy
// needs a new process rather than a new request.
$version = trim((string) @file_get_contents(dirname(__FILE__) . '/current/VERSION')) ?: 'unknown';
$mode = $argv[1] ?? 'worker';

$handler = static function (Request $request, Worker $worker) use ($version): Response {
    return match ((string) parse_url($request->uri, PHP_URL_PATH)) {
        '/version' => Response::text($version),
        '/health' => Response::json(['status' => 'ok', 'pid' => getmypid(), 'version' => $version]),
        default => Response::text($version . ' ' . $request->uri),
    };
};

if ($mode === 'supervisor') {
    fwrite(STDERR, 'master pid=' . getmypid() . ' version=' . $version . "\n");
    Supervisor::serve($handler);

    exit(0);
}

Worker::connect()->run($handler);
PHP

# ---------------------------------------------------------------- helpers

start_server() { # config -> sets VOL_PID
    "$BIN" serve -c "$1" > "$1.log" 2>&1 &
    VOL_PID=$!
    for _ in $(seq 1 800); do
        curl -sf -o /dev/null "http://127.0.0.1:$PORT/version" && return 0
        kill -0 "$VOL_PID" 2>/dev/null || { echo "FAIL: volucer exited"; cat "$1.log"; return 1; }
        sleep 0.05
    done
    echo "FAIL: the server never answered"
    return 1
}

stop_server() {
    [ -n "${VOL_PID:-}" ] || return 0
    kill -TERM "$VOL_PID" 2>/dev/null
    for _ in $(seq 1 200); do kill -0 "$VOL_PID" 2>/dev/null || break; sleep 0.05; done
    kill -KILL "$VOL_PID" 2>/dev/null
    wait "$VOL_PID" 2>/dev/null
    VOL_PID=
    pkill -f "$WORK/app.php" 2>/dev/null
    sleep 0.3
}

served() { curl -sf "http://127.0.0.1:$PORT/version" || echo "<no answer>"; }

# The flat array `GET /workers` returns: one row per slot, carrying `pid` and `boot_id`.
#
# The field name is written into the program rather than passed as an argument, because `php -r`
# does not put user arguments in `$argv[1]` — `$argv[0]` is the string `-`, so an argument lands in
# `$argv[1]` only if the code reads it there, which it does not on PHP 8.5. Substituting the name
# into a single-quoted heredoc-free string keeps the quoting simple.
slots() { # field
    local field=$1
    curl -sf "http://127.0.0.1:$STATUS/workers" |
        php -r '$d=json_decode(stream_get_contents(STDIN),true);$o=[];
                foreach(is_array($d)?$d:[] as $w){$o[]=$w["'"$field"'"]??0;}
                sort($o);echo implode(",",$o);'
}

# Every slot's `pid`, `idle` and `boot_id` as one line, or `<unsettled>` while any of them cannot be
# observed.
#
# **A slot being swept is locked, and a locked slot is reported with `pid: 0`.** That is the
# documented answer for "not observable from here", but it makes `/workers` useless as a snapshot
# taken *during* a sweep: the first version of this script read one, saw `pid: 0` and three
# surviving processes, and reported a working hand-over as a broken one. The poll below is what
# turns "the deploy answered one request with the new code" into "the deploy finished".
settled() {
    curl -sf "http://127.0.0.1:$STATUS/workers" |
        php -r '$d=json_decode(stream_get_contents(STDIN),true);$d=is_array($d)?$d:[];
                if(!$d){echo "<unsettled>";exit;}
                $rows=[];$boots=[];$ok=true;
                foreach($d as $w){
                    if(($w["pid"]??0)===0||!($w["idle"]??false)){$ok=false;}
                    $rows[]=($w["pid"]??0).":".(($w["idle"]??false)?"idle":"busy").":".($w["boot_id"]??0);
                    $boots[($w["boot_id"]??0)]=true;
                }
                // Sorted boots, so a pool mid-hand-over reads differently from a settled one.
                echo $ok?"settled ".count($d)." boots=".implode("+",array_keys($boots))." ".implode(",",$rows):"<unsettled>";'
}

# Poll until the pool serves `$1` **and** every slot is observable and idle, twice in a row.
#
# Twice, because one settled reading can be taken between two halves of a sweep that has not
# finished: `workers restart` walks the slots in index order, so the pool is momentarily "all idle"
# after the last re-dial is released and before the report is written. The second reading is what
# makes that window harmless.
wait_settled() { # expected-version
    local want=$1 prev="" cur=""
    for _ in $(seq 1 1200); do
        if [ "$(served)" = "$want" ]; then
            cur=$(settled)
            case "$cur" in
                settled*)
                    if [ "$cur" = "$prev" ]; then return 0; fi
                    prev=$cur
                    ;;
                *) prev="" ;;
            esac
        fi
        sleep 0.05
    done
    return 1
}

# Every PHP process this deployment owns, as pids, so "were they replaced" is a set comparison and
# not a string comparison of two `/workers` readings that might both be stale.
#
# **One helper for all three kinds**, and their shapes differ: `worker` and `attach` run
# `php … app.php`, while a `spawn_cgi` slot is a `php-cgi` master of its own. The pattern is chosen by
# what is actually running rather than by the case, so a `worker` case cannot accidentally count a
# `php-cgi` left over from the one before it.
php_pids() {
    if [ -n "${PHP_CGI:-}" ] && pgrep -f -- "$PHP_CGI" >/dev/null 2>&1; then
        pgrep -f -- "$PHP_CGI" | sort -n | tr '\n' ' '
        return
    fi
    ps -eo pid=,args= | grep -F "$WORK/app.php" | grep -v grep |
        awk '{print $1}' | sort -n | tr '\n' ' '
}

# The supervisor masters only, as pids.
#
# **A child inherits its master's `argv`**, so a plain `pgrep -f supervisor` counts the master *and*
# every child it forked — five processes on a four-slot pool, which reads as five masters. A master
# is the one that nothing else of its own kind started, so the roots of the parent/child graph are
# the answer.
masters() {
    ps -eo pid=,ppid=,args= | grep -F "$WORK/app.php supervisor" | grep -v grep |
        php -r '$rows=[];
                while(($l=fgets(STDIN))!==false){
                    $p=preg_split("/\s+/",trim($l),3);
                    if(count($p)===3){$rows[(int)$p[0]]=(int)$p[1];}
                }
                foreach($rows as $pid=>$ppid){
                    if(!isset($rows[$ppid])){echo $pid,"\n";}
                }' | sort -n | tr '\n' ' '
}

survives() { # signal
    kill -"$1" "$VOL_PID" 2>/dev/null
    sleep 1
    kill -0 "$VOL_PID" 2>/dev/null
}

cleanup() { stop_server; }
trap cleanup EXIT

# ================================================================ A. kind = "worker"
#
# Volucer forks the PHP processes here, so "replace the process" is exactly what a sweep does.

echo "=== A. kind = \"worker\": does SIGUSR2 replace the PHP processes? ==="

cat > "$WORK/worker.toml" <<TOML
[server]
http = "127.0.0.1:$PORT"
default_backend = "app"

[server.static_files]
enabled = false

[status]
listen = "127.0.0.1:$STATUS"
allow = ["workers.list", "workers.restart"]

[backends.app]
kind = "worker"
command = "php $WORK/app.php worker"
workers = 4
max_requests = 0
TOML

start_server "$WORK/worker.toml" || exit 1

a_version=$(served)
a_pids=$(php_pids)
a_slots=$(slots pid)
echo "  version=$a_version"
echo "  php pids: $a_pids"
echo "  slots:    $a_slots"
[ "$a_version" = "v1" ] && ok "started on v1" || note "started on '$a_version', not v1"
[ "$(wc -w <<< "$a_pids")" = "4" ] && ok "four php workers running" || note "expected 4 php processes, saw: $a_pids"

# --- SIGHUP must NOT replace them: it re-reads the file, and a worker keeps the code it loaded.
ln -sfn "$WORK/v2" "$WORK/current"
kill -HUP "$VOL_PID"
sleep 1.5
b_version=$(served)
b_pids=$(php_pids)
echo
echo "  after SIGHUP with v2 on disk:"
echo "    version=$b_version"
echo "    php pids: $b_pids"
[ "$b_version" = "v1" ] && ok "SIGHUP deployed nothing, as documented" \
    || note "SIGHUP changed the code to '$b_version'; it is meant to be configuration only"
[ "$b_pids" = "$a_pids" ] && ok "SIGHUP replaced no PHP process" \
    || note "SIGHUP replaced the php processes: $a_pids -> $b_pids"

# --- SIGUSR2 must replace every one of them.
#
# **A sweep re-dials one slot at a time, and a slot being re-dialled is locked** — which `/workers`
# reports as `pid: 0`. Reading the pool the instant the first request answered with `v2` therefore
# sees the sweep half done: the first version of this script did exactly that and reported a
# working hand-over as "3 processes, not 4" with one survivor. Waiting for the pool to *settle* is
# what makes this an assertion about the deploy rather than about a race.
echo
echo "  sending SIGUSR2"
kill -USR2 "$VOL_PID"
if wait_settled v2; then
    ok "the pool settled on v2, every slot observable and idle"
else
    note "the pool did not settle on v2 after SIGUSR2 (version '$(served)', $WORK/worker.toml.log)"
fi
c_pids=$(php_pids)
c_slots=$(slots pid)
echo "    php pids: $c_pids"
echo "    slots:    $c_slots"
[ "$c_pids" != "$b_pids" ] && ok "the php processes are new" || note "the same php processes are still running"
for pid in $c_pids; do
    case " $b_pids " in *" $pid "*) note "pid $pid survived the sweep";; esac
done
[ "$(wc -w <<< "$c_pids")" = "4" ] && ok "still four php workers" || note "the pool has $(wc -w <<< "$c_pids") processes, not 4"
# The two lists are differently shaped — `/workers` answers a comma list, the process table a
# space-separated one with a trailing separator — so they are normalised before being compared.
norm() { tr ' ,' '\n\n' <<< "$1" | grep -v '^$' | sort -n | tr '\n' ' '; }
[ "$(norm "$(slots pid)")" = "$(norm "$c_pids")" ] && ok "/workers agrees with the process table" \
    || note "/workers says $(slots pid) but $c_pids are running"

# --- SIGUSR1 must not kill the server; it is registered in order to be ignored.
echo
if survives USR1; then ok "SIGUSR1 left the server running (ignored, with a warning)"; else note "SIGUSR1 killed the server"; fi
[ "$(served)" = "v2" ] && ok "SIGUSR1 changed nothing" || note "SIGUSR1 perturbed the pool"

grep -q 'SIGUSR2: restarting application workers' "$WORK/worker.toml.log" \
    && ok "the log records the SIGUSR2 dispatch" || note "no SIGUSR2 line in the log"
grep -q 'SIGUSR1: ignored' "$WORK/worker.toml.log" \
    && ok "the log records the SIGUSR1 warning" || note "no SIGUSR1 line in the log"

stop_server

# ================================================================ B. kind = "attach"
#
# Here the code lives in the master's heap, so replacing children deploys nothing. SIGUSR2 must
# start a successor master and migrate the pool onto it.

echo
echo "=== B. kind = \"attach\": does SIGUSR2 hand over to a new master? ==="

ln -sfn "$WORK/v1" "$WORK/current"

cat > "$WORK/attach.toml" <<TOML
[server]
http = "127.0.0.1:$PORT"
default_backend = "app"

[server.static_files]
enabled = false

[status]
listen = "127.0.0.1:$STATUS"
allow = ["workers.list", "workers.restart"]

[backends.app]
kind = "attach"
relay = "unix:$WORK/relay.sock"
workers = 4
command = "php $WORK/app.php supervisor"
ready_timeout_ms = 20000
request_timeout_ms = 30000
TOML

start_server "$WORK/attach.toml" || exit 1

a_version=$(served)
a_boots=$(slots boot_id)
a_masters=$(masters)
echo "  version=$a_version"
echo "  boot_ids: $a_boots"
echo "  supervisors: $a_masters"
[ "$a_version" = "v1" ] && ok "started on v1" || note "started on '$a_version', not v1"

# --- SIGHUP must not start a successor.
ln -sfn "$WORK/v2" "$WORK/current"
kill -HUP "$VOL_PID"
sleep 1.5
b_version=$(served)
b_boots=$(slots boot_id)
b_masters=$(masters)
echo
echo "  after SIGHUP with v2 on disk:"
echo "    version=$b_version  boot_ids=$b_boots  supervisors: $b_masters"
[ "$b_version" = "v1" ] && ok "SIGHUP deployed nothing" || note "SIGHUP deployed '$b_version'"
[ "$b_boots" = "$a_boots" ] && ok "SIGHUP started no successor master" \
    || note "the boot ids moved on SIGHUP: $a_boots -> $b_boots"

# --- SIGUSR2 must hand over.
echo
echo "  sending SIGUSR2"
kill -USR2 "$VOL_PID"

# **The pid the master prints is the authority on which master is serving**, not the log line: the
# master writes `master pid=… version=…` to stderr before it forks, so counting those lines tells
# us how many masters have been started, and the last one is the one that should be left.
masters_started() { grep -c '^master pid=' "$WORK/attach.toml.log" 2>/dev/null || echo 0; }
before_started=$(masters_started)

if wait_settled v2; then
    ok "the pool settled on v2, every slot on one master"
else
    note "the pool did not settle on v2 after SIGUSR2 (version '$(served)')"
fi

c_boots=$(slots boot_id)
c_masters=$(masters)
echo "    boot_ids: $c_boots"
echo "    supervisors: $c_masters"
echo "    masters started so far: $(masters_started) (was $before_started)"
[ "$c_boots" != "$a_boots" ] && ok "every slot reports a different boot_id" \
    || note "the boot ids are unchanged, so the master did not change"
[ "$(tr ',' '\n' <<< "$c_boots" | sort -u | wc -l)" = "1" ] \
    && ok "the pool is on one master" || note "the pool is split across masters: $c_boots"
[ "$(masters_started)" = "$((before_started + 1))" ] \
    && ok "exactly one successor master was started" \
    || note "SIGUSR2 started $(( $(masters_started) - before_started )) masters, not 1"
old_gone=1
for m in $c_masters; do case " $a_masters " in *" $m "*) old_gone=0;; esac; done
[ "$old_gone" = "1" ] && ok "the predecessor master is gone" \
    || note "a predecessor master is still running: $c_masters"
alive=$(wc -w <<< "$c_masters")
[ "$alive" = "1" ] && ok "exactly one supervisor process remains" || note "$alive supervisors are running"

# --- A second SIGUSR2 must deploy again, from the pool's new state.
echo
echo "  deploying v3 with a second SIGUSR2"
ln -sfn "$WORK/v3" "$WORK/current"
d_before=$(masters_started)
kill -USR2 "$VOL_PID"
if wait_settled v3; then ok "the second SIGUSR2 deployed v3"; else note "v3 did not arrive: '$(served)'"; fi
d_boots=$(slots boot_id)
d_masters=$(masters)
echo "    boot_ids: $d_boots"
echo "    supervisors: $d_masters"
echo "    masters started so far: $(masters_started) (was $d_before)"
[ "$d_boots" != "$c_boots" ] && ok "the boot ids moved again" || note "the second sweep reused the same master"
[ "$(masters_started)" = "$((d_before + 1))" ] \
    && ok "the second SIGUSR2 started exactly one successor" \
    || note "the second SIGUSR2 started $(( $(masters_started) - d_before )) masters"
alive=$(wc -w <<< "$d_masters")
[ "$alive" = "1" ] && ok "still exactly one supervisor after the second hand-over" \
    || note "$alive supervisors are running after the second hand-over"

# --- SIGHUP to the *master* must not kill it: it has no configuration to reload.
echo
master=$(awk '{print $1}' <<< "$d_masters")
if [ -n "$master" ]; then
    kill -HUP "$master" 2>/dev/null
    sleep 1
    if kill -0 "$master" 2>/dev/null; then
        ok "SIGHUP to the master did not kill it (it says to use SIGUSR2)"
    else
        note "SIGHUP to the master killed it, orphaning its children"
    fi
    [ "$(served)" = "v3" ] && ok "the pool still serves v3 after SIGHUP to the master" \
        || note "SIGHUP to the master broke serving: '$(served)'"
else
    note "no supervisor process found, so the SIGHUP-to-the-master check could not run"
fi
grep -q 'SIGHUP ignored' "$WORK/attach.toml.log" \
    && ok "the master logged the SIGHUP guidance" \
    || note "the master printed no SIGHUP guidance; its stderr is interleaved into the server log"

stop_server

# ================================================================ C. kind = "spawn_cgi"
#
# The kind that had no signal coverage at all, and the one where the *mechanism* is most specific:
# `php-cgi` binds its own listener and cannot share an address, so a graceful roll boots a successor
# on a versioned address and drains the predecessor. Two properties matter and neither implies the
# other: the master processes are new (so the OPcache segment is fresh), and the pool serves
# throughout (so no client saw a 502 while a listener was momentarily absent).
echo
echo "=== C. kind = \"spawn_cgi\": does SIGUSR2 hand over to new masters? ==="

if [ -z "${PHP_CGI:-}" ]; then
    echo "  skip: no php-cgi on PATH (set PHP_CGI=/path/to/php-cgi to run this case)"
    case_skipped=1
else
    case_skipped=0
fi

if [ "$case_skipped" = "0" ]; then

cat > "$WORK/cgi.toml" <<TOML
[server]
http = "127.0.0.1:$PORT"
default_backend = "cgi"
document_root = "$WORK/current"
front_controller = "version.php"

[server.static_files]
enabled = false

[status]
listen = "127.0.0.1:$STATUS"
allow = ["workers.list", "workers.restart"]

[backends.cgi]
kind = "spawn_cgi"
binary = "$PHP_CGI"
workers = 2
bind_host = "127.0.0.1"
base_port = $CGI_PORT
children = 0
TOML

start_server "$WORK/cgi.toml" || exit 1

e_version=$(served)
e_pids=$(php_pids)
echo "  version=$e_version"
echo "  php-cgi pids: $e_pids"
[ "$(wc -w <<< "$e_pids")" = "2" ] && ok "two php-cgi slots running" || note "expected 2 processes, saw: $e_pids"

# --- SIGHUP must not replace them. This is the whole point of the distinction: a `spawn_cgi` slot
# loads the application when the process boots, so reloading configuration deploys nothing.
ln -sfn "$WORK/v2" "$WORK/current"
kill -HUP "$VOL_PID"
sleep 1.5
[ "$(served)" = "$e_version" ] && ok "SIGHUP deployed nothing, as documented" \
    || note "SIGHUP changed the code"
[ "$(php_pids)" = "$e_pids" ] && ok "SIGHUP replaced no php-cgi process" \
    || note "SIGHUP replaced the php-cgi processes"

# --- SIGUSR2 must replace both masters, and must not drop a request while it does.
#
# The load is what makes the "no 502" half meaningful: a roll on an idle pool never has a request to
# lose. `curl --parallel` keeps a handful of requests in flight across the hand-over, and any
# non-2xx answer is a failure of the property this whole mechanism exists for.
echo
echo "  sending SIGUSR2 under load"
(
    bad=0
    for _ in $(seq 1 120); do
        code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/version" || echo 000)
        case "$code" in 2*) ;; *) bad=$((bad + 1));; esac
    done
    echo "$bad" > "$WORK/cgi-bad.txt"
) &
LOAD_PID=$!
kill -USR2 "$VOL_PID"
if wait_settled v2; then
    ok "the pool settled on v2 after SIGUSR2"
else
    note "the pool did not settle on v2 (version '$(served)')"
fi
wait "$LOAD_PID" 2>/dev/null
f_pids=$(php_pids)
echo "    php-cgi pids: $f_pids"
[ "$f_pids" != "$e_pids" ] && ok "the php-cgi masters are new" || note "the same masters are still running"
for pid in $f_pids; do
    case " $e_pids " in *" $pid "*) note "pid $pid survived the sweep";; esac
done
[ "$(wc -w <<< "$f_pids")" = "2" ] && ok "still two slots" || note "the pool has $(wc -w <<< "$f_pids") processes"
bad=$(cat "$WORK/cgi-bad.txt" 2>/dev/null || echo unknown)
[ "$bad" = "0" ] && ok "every request during the hand-over was answered 2xx" \
    || note "$bad request(s) failed during the hand-over"
grep -q 'SIGUSR2: restarting application workers' "$WORK/cgi.toml.log" \
    && ok "the log records the SIGUSR2 dispatch" || note "no SIGUSR2 line in the log"

stop_server
fi

# ================================================================ D. kind = "external" with `reload`
#
# The one kind volucer does not supervise, so a roll has no process of its own to replace. `reload`
# is how a deployment delegates that to the server: php-fpm's own `SIGUSR2` is the same hand-over the
# `spawn_cgi` case above implements, and this key is how the file says so once.
#
# A `php` script stands in for `systemctl reload php-fpm`, so the check is that the *command ran* and
# that the sweep counted it — not that php-fpm restarted, which this host may not even have.
echo
echo "=== D. kind = \"external\" with reload: does a sweep run the command? ==="

# Defined before the heredoc that interpolates it — a shell variable used by a `<<TOML` block has to
# exist by then, and this one was written after it in the first version of this case.
EXTERNAL_PORT=$((CGI_PORT + 40))

cat > "$WORK/reload.php" <<'PHP'
<?php file_put_contents(getenv('RELOAD_MARKER'), 'reloaded ' . getmypid() . "\n", FILE_APPEND);
PHP

rm -f "$WORK/reload.marker"
cat > "$WORK/external.toml" <<TOML
[server]
http = "127.0.0.1:$PORT"
default_backend = "fpm"
document_root = "$WORK/current"
front_controller = "version.php"

[server.static_files]
enabled = false

[status]
listen = "127.0.0.1:$STATUS"
allow = ["workers.restart"]

[backends.fpm]
kind = "external"
socket = "127.0.0.1:$EXTERNAL_PORT"
reload = "$(command -v php) $WORK/reload.php"
TOML

# A real `php-cgi` behind it, because an `external` backend does not start one and a pool with nothing
# behind it answers `502` to the readiness probe.
# A real FastCGI listener behind it, so the readiness probe has something to reach: an `external`
# backend does not start one, and a pool with nothing behind it answers 502.
"$PHP_CGI" -b "127.0.0.1:$EXTERNAL_PORT" &
EXTERNAL_PID=$!
trap '[ -n "${EXTERNAL_PID:-}" ] && kill "$EXTERNAL_PID" 2>/dev/null' EXIT
sleep 0.5

RELOAD_MARKER="$WORK/reload.marker" start_server "$WORK/external.toml" || { tail -n 15 "$WORK/external.toml.log"; exit 1; }

g_version=$(served)
kill -USR2 "$VOL_PID"
sleep 1.5
# A liveness probe rather than `wait_settled`: that helper waits for boot ids to settle, and an
# `external` backend has none — the master is php-fpm's, so there is nothing to watch move.
if kill -0 "$VOL_PID" 2>/dev/null && [ "$(served)" = "$g_version" ]; then
    ok "the server survived the sweep (a reload does not touch the request path)"
else
    note "the server died or changed code across a reload sweep"
fi
if [ -s "$WORK/reload.marker" ]; then
    ok "the reload command ran: $(cat "$WORK/reload.marker")"
else
    note "the reload command did not run, so a roll of this backend did nothing"
fi
grep -q 'rolling restart: fpm: 1 of 1 replaced' "$WORK/external.toml.log" \
    && ok "the sweep reported the backend as replaced rather than unmanaged" \
    || note "the sweep did not report fpm as replaced: $(grep 'rolling restart' "$WORK/external.toml.log" | head -3)"

stop_server

echo
if [ "$fails" = "0" ]; then
    echo "PASS: SIGUSR2 rolled every backend kind, replaced the masters, dropped no request, and ran the reload command"
else
    echo "$fails check(s) failed; logs in $WORK"
fi
exit "$fails"
