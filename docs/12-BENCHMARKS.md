# Benchmarks

A comparison of Volucer, RoadRunner, FrankenPHP, ePHPm, and nginx with PHP-FPM, plus Volucer and nginx in front of a Swoole origin, using a shared benchmark harness. Results include throughput, latency, and process-tree memory.

Every server runs the same small web application — the `azera` benchmark app
from `volucer-competition`: routed controllers with middleware, ClarityEngine templates,
and an `Item` model over SQLite — so the numbers compare the servers rather than the
applications. Each section below measures one route of it, and the sentence under each
heading says what that route makes the server do.

All values come from committed benchmark results in
[`volucer-competition`](https://github.com/sailantis/volucer-competition). Tables and
charts are generated from the same measurements. Missing successful measurements are
shown as `-`, not as zero. The repository includes the method, raw rows, and controls.

Measurements were interleaved on the same host using the same harness and PHP build.
Each chart identifies its host, method, and measured software versions.

All arms ran with the same PHP configuration: OPcache enabled, the JIT enabled, and Xdebug disabled. Cache arms ran behind a disk-backed cache at a fixed 85% hit / 15% origin mix. TLS was off.

## C1 — Echo — `GET /echo`

A constant handler through the full HTTP path.

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

![GET /echo at c=64](images/benchmarks/benchmarks/benchmarks-echo-on-c64.svg?v=aedbc8f4e8)
![GET /echo at c=128](images/benchmarks/benchmarks/benchmarks-echo-on-c128.svg?v=98191ad361)
![GET /echo at c=256](images/benchmarks/benchmarks/benchmarks-echo-on-c256.svg?v=0ac8eb2383)
![GET /echo at c=384](images/benchmarks/benchmarks/benchmarks-echo-on-c384.svg?v=ff99c5f443)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | 10 | **396,229** | 0.87 ms | 2.58 ms | x1.0 |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **260,149** | 1.35 ms | 4.34 ms | x1.5 (1.49–1.55) |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **234,137** | 1.52 ms | 4.2 ms | x1.7 (1.63–1.74) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **228,289** | 1.36 ms | 5.53 ms | x1.7 (1.65–1.86) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **224,013** | 1.43 ms | 5.49 ms | x1.8 (1.69–1.85) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **209,319** | 0.95 ms | 44.96 ms | x1.9 (1.74–1.96) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **207,823** | 1.8 ms | 3.39 ms | x1.9 (1.79–2.00) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 lanes | **192,809** | 1.47 ms | 10 ms | x2.1 (2.00–2.08) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 16 lanes | **187,101** | 1.55 ms | 9.26 ms | x2.1 (2.07–2.15) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 | **179,196** | 2.03 ms | 4.63 ms | x2.2 (2.16–2.25) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 16 | **176,202** | 1.86 ms | 6.56 ms | x2.2 (2.17–2.30) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **174,348** | 1.99 ms | 4.87 ms | x2.3 (2.14–2.34) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **171,081** | 2.02 ms | 4.74 ms | x2.3 (2.15–2.50) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **153,149** | 1.71 ms | 44.32 ms | x2.6 (2.51–2.62) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **148,899** | 2.24 ms | 10.88 ms | x2.7 (2.57–2.72) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **147,590** | 2.46 ms | 5.38 ms | x2.7 (2.57–2.72) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **146,901** | 2.44 ms | 6.12 ms | x2.7 (2.64–2.74) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **144,971** | 1.39 ms | 13.59 ms | x2.7 (2.67–2.84) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **144,047** | 2.6 ms | 4.87 ms | x2.8 (2.67–2.94) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **139,714** | 2.74 ms | 4.07 ms | x2.8 (2.78–2.90) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **136,224** | 2.55 ms | 6.87 ms | x2.9 (2.86–2.97) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **122,523** | 0.97 ms | 73.84 ms | x3.2 (3.12–3.32) |
| volucer | attach (warm, unix relay) | 64 | **97,189** | 3.52 ms | 18.04 ms | x4.1 (3.94–4.09) |
| volucer | attach (warm, unix relay) | 32 | **96,868** | 3.87 ms | 20.94 ms | x4.1 (4.06–4.17) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **72,972** | 4.89 ms | 9.71 ms | x5.4 (5.30–5.45) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **66,705** | 5.39 ms | 10.36 ms | x5.9 (5.80–6.05) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **61,292** | 5.29 ms | 15.57 ms | x6.5 (6.41–6.69) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **61,264** | 5.48 ms | 14.89 ms | x6.5 (6.32–6.59) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **57,083** | 6.66 ms | 10.19 ms | x6.9 (6.67–7.06) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **56,668** | 6.11 ms | 15.98 ms | x7.0 (6.79–7.09) |
| RoadRunner | worker (warm, pipe) | 32 | **54,445** | 6.7 ms | 10.8 ms | x7.3 (7.09–7.33) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **53,030** | 6.95 ms | 12.32 ms | x7.5 (7.31–7.79) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **51,769** | 7.23 ms | 10.8 ms | x7.7 (7.42–7.84) |
| RoadRunner | worker (warm, pipe) | 12 | **43,583** | 8.66 ms | 11.28 ms | x9.1 (8.81–9.36) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **42,214** | 8.92 ms | 43.46 ms | x9.4 (9.09–9.50) |
| nginx + php-fpm | cold, unix socket | 64 | **39,428** | 9.53 ms | 13.75 ms | x10.0 (9.66–10.23) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **39,069** | 9.81 ms | 54.17 ms | x10.1 (9.68–10.23) |
| nginx + php-fpm | cold, unix socket | 32 | **38,583** | 9.89 ms | 12.11 ms | x10.3 (10.04–10.44) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **27,589** | 14.12 ms | 62.01 ms | x14.4 (13.93–14.68) |

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 96,868 | 97,189 | x1.00 (1.00–1.06) — tie |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 39,069 | 42,214 | x1.08 (1.06–1.09) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 153,149 | 148,899 | x0.97 (0.96–0.99) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 61,292 | 61,264 | x1.00 (0.98–1.02) — tie |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 → 16 lanes | 192,809 | 187,101 | x0.97 (0.96–0.98) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 57,083 | 56,668 | x0.99 (0.98–1.00) — tie |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 → 16 | 179,196 | 176,202 | x0.98 (0.98–0.99) |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 72,972 | 66,705 | x0.91 (0.90–0.92) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 38,583 | 39,428 | x1.02 (1.01–1.04) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 144,971 | 136,224 | x0.94 (0.92–0.96) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 51,769 | 53,030 | x1.02 (1.01–1.03) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 147,590 | 146,901 | x1.00 (0.97–1.02) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-echo.svg?v=48fa23fd74)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 119.2 (1,008) | 159.1 (1,916) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.9 (438) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.6 (448) | - | - | 107.3 (1,039) | 138.5 (1,997) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 87.4 (447) | - | - | 107.2 (1,043) | 137.6 (1,996) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 83.2 (89) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 68.7 (74) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.2 (350) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | - | - | 83.3 (359) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 70.0 (76) | 76.1 (82) | - | - | - |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit), lanes | - | - | - | 70.4 (76) | 76.6 (82) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 64.2 (357) | 70.3 (455) | - | - | - |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | - | - | - | 68.3 (367) | 75.6 (471) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 125.9 (498) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 117.1 (493) | - | - | 139.2 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 394.9 (829) | - | - | 862.8 (2,086) | - |
| FrankenPHP | worker (warm, embedded), threads | 147.9 (148) | 157.6 (158) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.3 (1,067) | 126.5 (2,049) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 95.9 (1,076) | 127.6 (2,047) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.8 (483) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.5 (478) | - | - | 114.2 (1,077) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 105.2 (108) | 117.7 (120) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 116.7 (119) | 131.0 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## C2 — Home — `GET /`

The landing page, rendered by a template, with no database access.

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

![GET / at c=64](images/benchmarks/benchmarks/benchmarks-root-on-c64.svg?v=266e31f0ca)
![GET / at c=128](images/benchmarks/benchmarks/benchmarks-root-on-c128.svg?v=dac09b3971)
![GET / at c=256](images/benchmarks/benchmarks/benchmarks-root-on-c256.svg?v=3947d9e6c7)
![GET / at c=384](images/benchmarks/benchmarks/benchmarks-root-on-c384.svg?v=8b082c0840)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | 10 | **316,403** | 1.06 ms | 3.32 ms | x1.0 |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **208,585** | 1.54 ms | 6.29 ms | x1.5 (1.41–1.71) |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **206,770** | 1.7 ms | 5.05 ms | x1.5 (1.48–1.54) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **198,268** | 1.64 ms | 6.22 ms | x1.6 (1.50–1.77) |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **193,793** | 1.74 ms | 5.87 ms | x1.6 (1.58–1.68) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **181,572** | 1.03 ms | 50.38 ms | x1.7 (1.62–1.79) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **181,430** | 2.03 ms | 5.49 ms | x1.7 (1.70–1.78) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **151,503** | 2.26 ms | 6.12 ms | x2.1 (1.96–2.29) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **145,775** | 2.38 ms | 5.69 ms | x2.2 (2.00–2.22) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 lanes | **135,982** | 1.88 ms | 15.3 ms | x2.3 (2.27–2.39) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 16 lanes | **134,093** | 2.16 ms | 14.07 ms | x2.4 (2.29–2.42) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **127,419** | 2.87 ms | 5.63 ms | x2.5 (2.40–2.55) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **126,069** | 2.85 ms | 7.08 ms | x2.5 (2.39–2.58) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **125,503** | 2.88 ms | 6.84 ms | x2.5 (2.46–2.64) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 | **125,142** | 2.97 ms | 6.21 ms | x2.5 (2.47–2.59) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 16 | **123,467** | 2.73 ms | 10.21 ms | x2.6 (2.48–2.63) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **111,205** | 2.01 ms | 81.12 ms | x2.8 (2.75–2.91) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **110,319** | 3.04 ms | 20.83 ms | x2.9 (2.77–2.99) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **108,370** | 3.34 ms | 6.82 ms | x2.9 (2.59–3.10) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **102,161** | 2 ms | 20.7 ms | x3.1 (3.02–3.16) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **99,514** | 3.45 ms | 11.25 ms | x3.2 (3.08–3.23) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **87,454** | 1.41 ms | 102 ms | x3.6 (3.48–3.67) |
| volucer | attach (warm, unix relay) | 64 | **79,117** | 4.41 ms | 21.6 ms | x4.0 (3.90–4.11) |
| volucer | attach (warm, unix relay) | 32 | **75,273** | 5.03 ms | 26.21 ms | x4.2 (4.01–4.34) |
| RoadRunner | worker (warm, pipe) | 32 | **41,575** | 8.82 ms | 13.16 ms | x7.6 (7.44–7.73) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **38,893** | 9.03 ms | 19.53 ms | x8.1 (7.92–8.20) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **38,840** | 9.04 ms | 21.08 ms | x8.1 (7.95–9.11) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **36,051** | 10.46 ms | 16.15 ms | x8.8 (8.57–9.02) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **35,813** | 9.7 ms | 23.28 ms | x8.8 (8.58–9.08) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **35,202** | 10.55 ms | 16.47 ms | x9.0 (8.71–9.24) |
| RoadRunner | worker (warm, pipe) | 12 | **35,006** | 10.81 ms | 13.43 ms | x9.0 (8.80–9.17) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **34,645** | 10.87 ms | 14.91 ms | x9.1 (8.89–9.39) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **29,385** | 12.88 ms | 65.89 ms | x10.8 (10.52–10.97) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **27,318** | 14.03 ms | 75.97 ms | x11.6 (11.30–11.77) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **26,406** | 14.45 ms | 17.38 ms | x12.0 (11.71–12.15) |
| nginx + php-fpm | cold, unix socket | 64 | **25,624** | 14.69 ms | 20.41 ms | x12.3 (12.06–12.63) |
| nginx + php-fpm | cold, unix socket | 32 | **25,106** | 15.23 ms | 17.77 ms | x12.6 (12.31–12.90) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **23,055** | 16.49 ms | 20.23 ms | x13.7 (13.37–14.03) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **19,504** | 19.92 ms | 79.09 ms | x16.2 (15.84–16.60) |

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 75,273 | 79,117 | x1.05 (1.02–1.09) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 27,318 | 29,385 | x1.08 (1.07–1.08) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 111,205 | 110,319 | x0.99 (0.97–0.99) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 38,893 | 38,840 | x1.00 (0.90–1.01) — tie |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 → 16 lanes | 135,982 | 134,093 | x0.99 (0.98–0.99) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 36,051 | 35,813 | x0.99 (0.99–1.00) — tie |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 → 16 | 125,142 | 123,467 | x0.99 (0.98–1.00) — tie |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 26,406 | 23,055 | x0.87 (0.86–0.88) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 25,106 | 25,624 | x1.02 (1.02–1.03) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 102,161 | 99,514 | x0.97 (0.97–0.98) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 34,645 | 35,202 | x1.02 (1.01–1.03) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 127,419 | 125,503 | x0.98 (0.97–1.00) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-root.svg?v=48fa23fd74)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 119.2 (1,008) | 159.1 (1,916) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.9 (438) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.6 (448) | - | - | 107.3 (1,039) | 138.5 (1,997) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 87.4 (447) | - | - | 107.2 (1,043) | 137.6 (1,996) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 83.2 (89) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 68.7 (74) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.2 (350) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | - | - | 83.3 (359) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 70.0 (76) | 76.1 (82) | - | - | - |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit), lanes | - | - | - | 70.4 (76) | 76.6 (82) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 64.2 (357) | 70.3 (455) | - | - | - |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | - | - | - | 68.3 (367) | 75.6 (471) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 125.9 (498) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 117.1 (493) | - | - | 139.2 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 394.9 (829) | - | - | 862.8 (2,086) | - |
| FrankenPHP | worker (warm, embedded), threads | 147.9 (148) | 157.6 (158) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.3 (1,067) | 126.5 (2,049) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 95.9 (1,076) | 127.6 (2,047) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.8 (483) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.5 (478) | - | - | 114.2 (1,077) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 105.2 (108) | 117.7 (120) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 116.7 (119) | 131.0 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## C6 — API Items — `GET /api/items-fast`

The ORM API request without row hydration: rows fetched as plain data, serialized as JSON.

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

![GET /api/items-fast at c=64](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c64.svg?v=2ee6b45ed0)
![GET /api/items-fast at c=128](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c128.svg?v=6e111db1c5)
![GET /api/items-fast at c=256](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c256.svg?v=719792f95a)
![GET /api/items-fast at c=384](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c384.svg?v=5a096ce8f8)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | 10 | **292,600** | 1.1 ms | 5.41 ms | x1.0 |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **214,690** | 1.62 ms | 4.6 ms | x1.4 (1.31–1.44) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **212,225** | 1.56 ms | 6.53 ms | x1.4 (1.35–1.51) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **205,119** | 1.5 ms | 6.29 ms | x1.4 (1.40–1.44) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **173,195** | 0.9 ms | 56.39 ms | x1.7 (1.66–1.71) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **153,487** | 2.22 ms | 5.78 ms | x1.9 (1.79–1.92) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **153,456** | 2.25 ms | 5.64 ms | x1.9 (1.78–1.99) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **135,655** | 2.33 ms | 7.96 ms | x2.2 (2.13–2.18) |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **120,695** | 2.94 ms | 7.18 ms | x2.4 (2.36–2.51) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **110,766** | 2.8 ms | 10.72 ms | x2.6 (2.60–2.71) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **104,102** | 3.51 ms | 7.23 ms | x2.8 (2.75–2.87) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **103,840** | 3.58 ms | 6.16 ms | x2.8 (2.73–2.86) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **99,207** | 3.75 ms | 11.76 ms | x2.9 (2.89–3.05) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 16 lanes | **81,502** | 3.98 ms | 28.65 ms | x3.6 (3.55–3.65) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 lanes | **79,130** | 4.14 ms | 30.13 ms | x3.7 (3.66–3.76) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 16 | **73,166** | 4.94 ms | 16.38 ms | x4.0 (3.96–4.13) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 | **72,378** | 5.15 ms | 11.05 ms | x4.0 (4.02–4.17) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **68,306** | 4.59 ms | 112 ms | x4.3 (4.23–4.37) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **67,502** | 3.23 ms | 144 ms | x4.3 (4.30–4.39) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **66,139** | 4.85 ms | 28.52 ms | x4.4 (4.39–4.51) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **65,316** | 3.38 ms | 37 ms | x4.5 (4.43–4.56) |
| volucer | attach (warm, unix relay) | 64 | **63,169** | 5.66 ms | 28.27 ms | x4.6 (4.54–4.70) |
| volucer | attach (warm, unix relay) | 32 | **61,257** | 6.24 ms | 34.27 ms | x4.8 (4.66–4.87) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **55,578** | 6.5 ms | 13.02 ms | x5.3 (5.20–5.38) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **51,738** | 7.57 ms | 147 ms | x5.7 (5.59–5.73) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **47,028** | 8.03 ms | 10.67 ms | x6.2 (6.04–6.26) |
| RoadRunner | worker (warm, pipe) | 32 | **36,246** | 10.26 ms | 14.52 ms | x8.1 (7.97–8.19) |
| RoadRunner | worker (warm, pipe) | 12 | **31,081** | 12.26 ms | 14.95 ms | x9.4 (9.22–9.67) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **18,280** | 19.55 ms | 38.75 ms | x16.0 (15.63–16.33) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **17,720** | 21.28 ms | 28.25 ms | x16.5 (16.34–16.89) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **17,388** | 20.98 ms | 38.56 ms | x16.8 (16.60–17.20) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **16,904** | 22.51 ms | 27.39 ms | x17.3 (16.99–17.83) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **16,221** | 20.17 ms | 48.62 ms | x18.0 (17.82–18.31) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **15,650** | 24.39 ms | 33.94 ms | x18.7 (18.50–19.06) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **14,386** | 26.46 ms | 145 ms | x20.3 (19.82–20.91) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **14,381** | 26.62 ms | 124 ms | x20.3 (20.09–20.57) |
| nginx + php-fpm | cold, unix socket | 64 | **13,674** | 27.85 ms | 33.28 ms | x21.4 (20.94–21.64) |
| nginx + php-fpm | cold, unix socket | 32 | **13,654** | 28.02 ms | 31.21 ms | x21.4 (21.12–22.05) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **10,471** | 36.76 ms | 143 ms | x27.9 (27.63–28.57) |

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 61,257 | 63,169 | x1.03 (1.01–1.05) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 14,381 | 14,386 | x1.00 (0.96–1.02) — tie |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 67,502 | 68,306 | x1.01 (1.00–1.02) — tie |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 17,388 | 18,280 | x1.05 (1.04–1.07) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 → 16 lanes | 79,130 | 81,502 | x1.03 (1.02–1.04) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 15,650 | 16,221 | x1.04 (1.03–1.04) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 → 16 | 72,378 | 73,166 | x1.01 (1.00–1.02) — tie |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 47,028 | 55,578 | x1.18 (1.16–1.19) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 13,654 | 13,674 | x1.00 (1.00–1.02) — tie |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 65,316 | 66,139 | x1.01 (1.00–1.02) — tie |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 16,904 | 17,720 | x1.05 (1.04–1.06) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 103,840 | 104,102 | x1.00 (0.99–1.02) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-api-items-fast.svg?v=48fa23fd74)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 119.2 (1,008) | 159.1 (1,916) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.9 (438) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.6 (448) | - | - | 107.3 (1,039) | 138.5 (1,997) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 87.4 (447) | - | - | 107.2 (1,043) | 137.6 (1,996) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 83.2 (89) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 68.7 (74) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.2 (350) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | - | - | 83.3 (359) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 70.0 (76) | 76.1 (82) | - | - | - |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit), lanes | - | - | - | 70.4 (76) | 76.6 (82) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 64.2 (357) | 70.3 (455) | - | - | - |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | - | - | - | 68.3 (367) | 75.6 (471) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 125.9 (498) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 117.1 (493) | - | - | 139.2 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 394.9 (829) | - | - | 862.8 (2,086) | - |
| FrankenPHP | worker (warm, embedded), threads | 147.9 (148) | 157.6 (158) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.3 (1,067) | 126.5 (2,049) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 95.9 (1,076) | 127.6 (2,047) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.8 (483) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.5 (478) | - | - | 114.2 (1,077) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 105.2 (108) | 117.7 (120) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 116.7 (119) | 131.0 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## C5 — HTML Items — `GET /items-fast`

The ORM page without row hydration: rows fetched as plain data, rendered by a template.

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

![GET /items-fast at c=64](images/benchmarks/benchmarks/benchmarks-items-fast-on-c64.svg?v=dd91008794)
![GET /items-fast at c=128](images/benchmarks/benchmarks/benchmarks-items-fast-on-c128.svg?v=1ef14ea5e7)
![GET /items-fast at c=256](images/benchmarks/benchmarks/benchmarks-items-fast-on-c256.svg?v=e1d3a93d1d)
![GET /items-fast at c=384](images/benchmarks/benchmarks/benchmarks-items-fast-on-c384.svg?v=32272be6a3)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | 10 | **226,896** | 1.22 ms | 10.52 ms | x1.0 |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **208,602** | 1.7 ms | 5.7 ms | x1.1 (1.05–1.18) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **182,008** | 1.64 ms | 9.35 ms | x1.2 (1.22–1.31) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **173,410** | 1.8 ms | 8.56 ms | x1.3 (1.29–1.34) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **141,942** | 2.39 ms | 6.38 ms | x1.6 (1.58–1.65) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **141,622** | 2.41 ms | 6.28 ms | x1.6 (1.58–1.71) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **132,476** | 0.92 ms | 71.31 ms | x1.7 (1.68–1.74) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **88,771** | 3.96 ms | 9.35 ms | x2.6 (2.53–2.60) |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **77,067** | 4.63 ms | 10.55 ms | x2.9 (2.90–3.04) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **75,046** | 4.87 ms | 9.27 ms | x3.0 (2.96–3.12) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **73,916** | 5.05 ms | 8.26 ms | x3.1 (3.00–3.16) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **71,050** | 5.46 ms | 15.79 ms | x3.2 (3.14–3.26) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **66,694** | 5.49 ms | 18.56 ms | x3.4 (3.38–3.50) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 16 lanes | **66,054** | 4.32 ms | 34.42 ms | x3.4 (3.37–3.51) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 lanes | **65,488** | 4.4 ms | 34.39 ms | x3.5 (3.42–3.55) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 | **61,153** | 6.05 ms | 13.19 ms | x3.7 (3.67–3.79) |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 16 | **60,982** | 5.76 ms | 18.43 ms | x3.7 (3.66–3.82) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **55,770** | 5.64 ms | 142 ms | x4.1 (4.03–4.11) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **55,190** | 4.01 ms | 173 ms | x4.1 (4.04–4.16) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **54,338** | 5.95 ms | 34.03 ms | x4.2 (4.08–4.25) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **53,640** | 4.34 ms | 45.5 ms | x4.2 (4.15–4.34) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **44,563** | 9.01 ms | 168 ms | x5.1 (5.06–5.14) |
| volucer | attach (warm, unix relay) | 64 | **43,823** | 8.42 ms | 39.85 ms | x5.2 (5.12–5.23) |
| volucer | attach (warm, unix relay) | 32 | **42,823** | 8.93 ms | 48.9 ms | x5.3 (5.23–5.49) |
| RoadRunner | worker (warm, pipe) | 32 | **25,969** | 14.53 ms | 18.95 ms | x8.7 (8.64–9.00) |
| RoadRunner | worker (warm, pipe) | 12 | **23,180** | 16.5 ms | 19.16 ms | x9.8 (9.66–9.93) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **19,233** | 19.95 ms | 22.6 ms | x11.8 (11.62–12.17) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **18,909** | 20.15 ms | 24.12 ms | x12.0 (11.79–12.42) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **14,088** | 25.98 ms | 47.53 ms | x16.1 (15.82–16.34) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **13,902** | 26.25 ms | 48.44 ms | x16.3 (16.14–16.76) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **13,657** | 27.63 ms | 35.29 ms | x16.6 (16.44–16.93) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **13,221** | 28.73 ms | 34.13 ms | x17.2 (16.87–17.63) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **13,029** | 24.99 ms | 61.03 ms | x17.4 (17.20–17.77) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **12,860** | 29.54 ms | 40.74 ms | x17.6 (17.45–18.04) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **11,553** | 33.15 ms | 152 ms | x19.6 (19.37–20.17) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **11,356** | 33.55 ms | 179 ms | x20.0 (19.79–20.29) |
| nginx + php-fpm | cold, unix socket | 32 | **11,011** | 34.68 ms | 38.41 ms | x20.6 (20.24–21.07) |
| nginx + php-fpm | cold, unix socket | 64 | **10,951** | 34.71 ms | 41.11 ms | x20.7 (20.22–21.08) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **8,580** | 44.66 ms | 175 ms | x26.4 (26.32–26.73) |

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 42,823 | 43,823 | x1.02 (1.02–1.05) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 11,553 | 11,356 | x0.98 (0.98–1.00) — tie |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 55,190 | 55,770 | x1.01 (1.00–1.02) — tie |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 13,902 | 14,088 | x1.01 (1.01–1.03) |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit) | 12 → 16 lanes | 65,488 | 66,054 | x1.01 (1.00–1.02) — tie |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 12,860 | 13,029 | x1.01 (0.99–1.02) — tie |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | 12 → 16 | 61,153 | 60,982 | x1.00 (0.99–1.01) — tie |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 19,233 | 18,909 | x0.98 (0.96–1.00) — tie |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 11,011 | 10,951 | x0.99 (0.99–1.01) — tie |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 53,640 | 54,338 | x1.01 (1.00–1.02) — tie |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 13,221 | 13,657 | x1.03 (1.02–1.06) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 73,916 | 75,046 | x1.02 (1.00–1.03) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-items-fast.svg?v=48fa23fd74)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 119.2 (1,008) | 159.1 (1,916) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.9 (438) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.6 (448) | - | - | 107.3 (1,039) | 138.5 (1,997) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 87.4 (447) | - | - | 107.2 (1,043) | 137.6 (1,996) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 83.2 (89) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 68.7 (74) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.2 (350) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (per worker, disk, 85/15 hit) | - | - | 83.3 (359) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 70.0 (76) | 76.1 (82) | - | - | - |
| volucer | embedded_language, per_request + HTTP cache (disk, 85/15 hit), lanes | - | - | - | 70.4 (76) | 76.6 (82) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 64.2 (357) | 70.3 (455) | - | - | - |
| volucer | embedded_prefork, per_request + HTTP cache (per worker, disk, 85/15 hit) | - | - | - | 68.3 (367) | 75.6 (471) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 125.9 (498) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 117.1 (493) | - | - | 139.2 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 394.9 (829) | - | - | 862.8 (2,086) | - |
| FrankenPHP | worker (warm, embedded), threads | 147.9 (148) | 157.6 (158) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.3 (1,067) | 126.5 (2,049) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 95.9 (1,076) | 127.6 (2,047) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.8 (483) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.5 (478) | - | - | 114.2 (1,077) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 105.2 (108) | 117.7 (120) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 116.7 (119) | 131.0 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## What was measured

These are the software versions recorded for this benchmark run. Results may differ with other versions or builds. The values come from the run metadata and raw measurements in [`volucer-competition`](https://github.com/sailantis/volucer-competition).

| what | version |
|---|---|
| PHP (CLI) | PHP 8.5.11 (cli) |
| PHP (CGI) | PHP 8.5.11 (cgi-fcgi) |
| PHP (FPM) | PHP 8.5.11 (fpm-fcgi) |
| Volucer | volucer 0.10.0-rc.8 |
| Volucer commit | 33d5117b |
| ePHPm | 0.20.1 |
| Swoole | 6.2.3 |
| RoadRunner | 3.0.1 |
| FrankenPHP | v1.13.4 |
| nginx | nginx/1.30.9 (worker_processes 4) |
| Bench app commit | 25a08bc |

Each chart also identifies the host, measurement method, and software versions, so it can be understood independently of this page.
