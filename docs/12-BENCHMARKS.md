# Benchmarks

A comparison of Volucer, RoadRunner, FrankenPHP, and nginx with PHP-FPM using a shared benchmark harness. Results include throughput, latency, and process-tree memory.

All values come from committed benchmark results in
[`volucer-competition`](https://github.com/sailantis/volucer-competition). Tables and
charts are generated from the same measurements. Missing successful measurements are
shown as `-`, not as zero. The repository includes the method, raw rows, and controls.

Measurements were interleaved on the same host using the same harness and PHP build.
Each chart identifies its host, method, and measured software versions.

## C1 — Echo — `GET /echo`

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

### OPcache on

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-echo-on-c64.svg?v=0f89f7d5e8)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-echo-on-c128.svg?v=e28318d2f0)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-echo-on-c256.svg?v=460f89ce58)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-echo-on-c384.svg?v=37fd2c913c)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | 10 | **399,485** | 0.87 ms | 2.54 ms | x1.0 |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **262,467** | 1.37 ms | 4.07 ms | x1.5 (1.49–1.54) |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **234,436** | 1.52 ms | 4.55 ms | x1.7 (1.65–1.74) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **219,487** | 1.46 ms | 5.39 ms | x1.8 (1.73–1.89) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **217,326** | 1.47 ms | 5.44 ms | x1.8 (1.61–1.96) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **209,548** | 0.94 ms | 44.37 ms | x1.9 (1.78–1.93) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **193,719** | 1.89 ms | 3.48 ms | x2.1 (1.91–2.10) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **170,359** | 2.04 ms | 4.98 ms | x2.3 (2.25–2.51) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **170,116** | 2.05 ms | 4.85 ms | x2.3 (2.29–2.51) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **152,251** | 1.71 ms | 44.51 ms | x2.6 (2.54–2.65) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **149,354** | 2.25 ms | 10.61 ms | x2.7 (2.62–2.69) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **149,262** | 2.45 ms | 5.22 ms | x2.7 (2.67–2.69) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **147,227** | 2.44 ms | 5.9 ms | x2.7 (2.67–2.76) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **143,469** | 1.45 ms | 13.58 ms | x2.8 (2.69–2.83) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **138,500** | 2.7 ms | 5.07 ms | x2.9 (2.79–2.94) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **137,401** | 2.79 ms | 4.3 ms | x2.9 (2.79–2.91) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **132,744** | 2.64 ms | 7.19 ms | x3.0 (2.93–3.09) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **121,807** | 0.97 ms | 74.76 ms | x3.3 (3.25–3.31) |
| volucer | attach (warm, unix relay) | 64 | **96,008** | 3.62 ms | 17.85 ms | x4.2 (4.08–4.17) |
| volucer | attach (warm, unix relay) | 32 | **94,239** | 3.98 ms | 21.4 ms | x4.2 (4.15–4.32) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **71,485** | 5.03 ms | 9.88 ms | x5.6 (5.50–5.61) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **65,272** | 5.53 ms | 10.67 ms | x6.1 (6.02–6.12) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **60,719** | 5.41 ms | 15.53 ms | x6.6 (6.39–6.63) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **60,422** | 5.56 ms | 15.16 ms | x6.6 (6.46–6.66) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **56,582** | 6.69 ms | 10.33 ms | x7.1 (6.92–7.12) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **56,422** | 5.91 ms | 15.88 ms | x7.1 (6.94–7.13) |
| RoadRunner | worker (warm, pipe) | 32 | **53,963** | 6.76 ms | 10.86 ms | x7.4 (7.26–7.44) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **52,869** | 6.99 ms | 12.17 ms | x7.6 (7.41–7.60) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **51,621** | 7.26 ms | 10.79 ms | x7.7 (7.60–7.77) |
| RoadRunner | worker (warm, pipe) | 12 | **42,729** | 8.85 ms | 11.37 ms | x9.3 (8.87–9.46) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **41,838** | 9 ms | 44.19 ms | x9.5 (9.41–9.55) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **39,053** | 9.81 ms | 54.3 ms | x10.2 (10.01–10.35) |
| nginx + php-fpm | cold, unix socket | 64 | **38,646** | 9.7 ms | 14.13 ms | x10.3 (10.09–10.39) |
| nginx + php-fpm | cold, unix socket | 32 | **37,366** | 10.2 ms | 12.35 ms | x10.7 (10.50–10.69) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **27,191** | 14.36 ms | 65.33 ms | x14.7 (14.14–14.81) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **39,053** | x1.05 |
| 32 | nginx + php-fpm | cold, unix socket | **37,366** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **41,838** | x1.08 |
| 64 | nginx + php-fpm | cold, unix socket | **38,646** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 94,239 | 96,008 | x1.02 (1.01–1.05) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 39,053 | 41,838 | x1.07 (1.06–1.08) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 152,251 | 149,354 | x0.98 (0.97–0.99) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 60,719 | 60,422 | x1.00 (0.99–1.00) — tie |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 56,582 | 56,422 | x1.00 (0.99–1.00) — tie |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 71,485 | 65,272 | x0.91 (0.91–0.92) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 37,366 | 38,646 | x1.03 (1.01–1.05) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 143,469 | 132,744 | x0.93 (0.91–0.93) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 51,621 | 52,869 | x1.02 (1.02–1.04) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 149,262 | 147,227 | x0.99 (0.98–1.00) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-echo.svg?v=83d6bd6ae8)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 118.3 (1,009) | 158.2 (1,919) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.5 (440) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.8 (449) | - | - | 106.3 (1,047) | 137.1 (2,003) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 86.2 (447) | - | - | 106.4 (1,047) | 137.0 (1,998) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 82.1 (88) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 67.2 (73) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.1 (349) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | - | - | 79.3 (350) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 69.1 (75) | 74.8 (80) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 63.1 (355) | 69.5 (455) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 124.4 (497) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 112.6 (489) | - | - | 141.5 (1,081) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 395.1 (831) | - | - | 862.8 (2,085) | - |
| FrankenPHP | worker (warm, embedded), threads | 149.2 (149) | 159.9 (160) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.8 (1,073) | 126.8 (2,051) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 96.3 (1,073) | 127.4 (2,048) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.6 (482) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.2 (478) | - | - | 113.6 (1,079) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 103.7 (106) | 118.4 (121) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 115.7 (118) | 131.4 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## C2 — Home — `GET /`

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

### OPcache on

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-root-on-c64.svg?v=7e20035a3b)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-root-on-c128.svg?v=5cece60ec7)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-root-on-c256.svg?v=76c6e68bc9)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-root-on-c384.svg?v=e5665d9284)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | 10 | **315,762** | 1.06 ms | 3.1 ms | x1.0 |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **210,942** | 1.68 ms | 5.04 ms | x1.5 (1.43–1.60) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **197,538** | 1.61 ms | 6.35 ms | x1.6 (1.52–1.69) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **196,633** | 1.62 ms | 6.2 ms | x1.6 (1.53–1.67) |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **194,998** | 1.75 ms | 5.81 ms | x1.6 (1.62–1.66) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **180,254** | 2.02 ms | 5.35 ms | x1.8 (1.72–1.80) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **177,609** | 1.09 ms | 52.46 ms | x1.8 (1.67–1.87) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **150,018** | 2.31 ms | 5.9 ms | x2.1 (2.01–2.24) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **145,046** | 2.4 ms | 5.96 ms | x2.2 (1.99–2.24) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **126,909** | 2.89 ms | 5.77 ms | x2.5 (2.44–2.55) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **125,226** | 2.9 ms | 7.14 ms | x2.5 (2.48–2.58) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **124,549** | 2.89 ms | 6.85 ms | x2.5 (2.48–2.62) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **117,011** | 3.2 ms | 5.56 ms | x2.7 (2.59–2.80) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **110,530** | 2.06 ms | 83.2 ms | x2.9 (2.81–2.93) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **110,081** | 2.98 ms | 23.55 ms | x2.9 (2.82–2.92) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **100,732** | 2.06 ms | 20.97 ms | x3.1 (3.08–3.21) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **98,689** | 3.54 ms | 11.42 ms | x3.2 (3.13–3.31) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **87,058** | 1.42 ms | 103 ms | x3.6 (3.59–3.68) |
| volucer | attach (warm, unix relay) | 64 | **79,244** | 4.44 ms | 21.62 ms | x4.0 (3.93–4.10) |
| volucer | attach (warm, unix relay) | 32 | **75,203** | 5.03 ms | 26.56 ms | x4.2 (4.09–4.34) |
| RoadRunner | worker (warm, pipe) | 32 | **41,395** | 8.85 ms | 13.24 ms | x7.6 (7.46–7.81) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **38,805** | 9.09 ms | 19.45 ms | x8.1 (8.01–8.25) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **38,285** | 9.18 ms | 20.52 ms | x8.2 (8.16–8.39) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **35,770** | 10.47 ms | 15.82 ms | x8.8 (8.70–8.96) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **35,488** | 9.38 ms | 22.92 ms | x8.9 (8.75–9.13) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **35,148** | 10.59 ms | 16.54 ms | x9.0 (8.85–9.19) |
| RoadRunner | worker (warm, pipe) | 12 | **34,583** | 10.93 ms | 13.64 ms | x9.1 (8.94–9.36) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **34,368** | 10.99 ms | 14.98 ms | x9.2 (9.05–9.31) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **28,923** | 13.09 ms | 66.95 ms | x10.9 (10.76–11.10) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **27,091** | 14.15 ms | 76.51 ms | x11.7 (11.43–11.75) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **25,977** | 14.67 ms | 17.59 ms | x12.2 (11.97–12.57) |
| nginx + php-fpm | cold, unix socket | 64 | **25,100** | 14.94 ms | 20.9 ms | x12.6 (12.29–12.93) |
| nginx + php-fpm | cold, unix socket | 32 | **24,678** | 15.48 ms | 18.11 ms | x12.8 (12.57–13.10) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **22,252** | 17.05 ms | 20.94 ms | x14.2 (13.70–43.03) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **19,214** | 20.27 ms | 80.91 ms | x16.4 (16.27–16.76) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **27,091** | x1.10 |
| 32 | nginx + php-fpm | cold, unix socket | **24,678** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **28,923** | x1.15 |
| 64 | nginx + php-fpm | cold, unix socket | **25,100** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 75,203 | 79,244 | x1.05 (1.02–1.09) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 27,091 | 28,923 | x1.07 (1.05–1.07) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 110,530 | 110,081 | x1.00 (0.98–1.00) — tie |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 38,805 | 38,285 | x0.99 (0.98–1.00) — tie |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 35,770 | 35,488 | x0.99 (0.98–1.01) — tie |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 25,977 | 22,252 | x0.86 (0.29–0.87) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 24,678 | 25,100 | x1.02 (1.01–1.03) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 100,732 | 98,689 | x0.98 (0.97–0.98) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 34,368 | 35,148 | x1.02 (1.01–1.03) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 126,909 | 124,549 | x0.98 (0.97–0.99) |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-root.svg?v=83d6bd6ae8)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 118.3 (1,009) | 158.2 (1,919) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.5 (440) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.8 (449) | - | - | 106.3 (1,047) | 137.1 (2,003) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 86.2 (447) | - | - | 106.4 (1,047) | 137.0 (1,998) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 82.1 (88) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 67.2 (73) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.1 (349) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | - | - | 79.3 (350) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 69.1 (75) | 74.8 (80) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 63.1 (355) | 69.5 (455) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 124.4 (497) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 112.6 (489) | - | - | 141.5 (1,081) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 395.1 (831) | - | - | 862.8 (2,085) | - |
| FrankenPHP | worker (warm, embedded), threads | 149.2 (149) | 159.9 (160) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.8 (1,073) | 126.8 (2,051) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 96.3 (1,073) | 127.4 (2,048) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.6 (482) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.2 (478) | - | - | 113.6 (1,079) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 103.7 (106) | 118.4 (121) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 115.7 (118) | 131.4 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## C6 — API Items — `GET /api/items-fast`

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

### OPcache on

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c64.svg?v=e61df32118)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c128.svg?v=f28411b354)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c256.svg?v=2f899cecfd)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c384.svg?v=f80962fa2c)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | 10 | **292,737** | 1.08 ms | 5.37 ms | x1.0 |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **212,230** | 1.65 ms | 5.42 ms | x1.4 (1.29–1.44) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **205,879** | 1.48 ms | 6.46 ms | x1.4 (1.36–1.44) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **199,361** | 1.56 ms | 7.05 ms | x1.5 (1.41–1.58) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **170,895** | 0.92 ms | 57.68 ms | x1.7 (1.69–1.73) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **161,553** | 2.14 ms | 5.3 ms | x1.8 (1.77–1.92) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **160,891** | 2.12 ms | 5.45 ms | x1.8 (1.69–1.84) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **135,492** | 2.36 ms | 7.93 ms | x2.2 (2.12–2.23) |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **121,619** | 2.93 ms | 7.31 ms | x2.4 (2.35–2.46) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **110,278** | 2.84 ms | 10.91 ms | x2.7 (2.60–2.72) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **103,655** | 3.58 ms | 6.26 ms | x2.8 (2.77–2.86) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **102,699** | 3.54 ms | 7.52 ms | x2.9 (2.82–2.89) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **98,220** | 3.8 ms | 12.21 ms | x3.0 (2.96–3.02) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **68,163** | 4.57 ms | 113 ms | x4.3 (4.21–4.34) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **67,082** | 3.21 ms | 145 ms | x4.4 (4.32–4.44) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **65,221** | 4.89 ms | 28.98 ms | x4.5 (4.36–4.51) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **64,745** | 3.43 ms | 37.56 ms | x4.5 (4.42–4.59) |
| volucer | attach (warm, unix relay) | 64 | **62,611** | 5.73 ms | 28.36 ms | x4.7 (4.50–4.76) |
| volucer | attach (warm, unix relay) | 32 | **60,358** | 6.33 ms | 35.16 ms | x4.9 (4.76–4.96) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **54,365** | 6.66 ms | 13.03 ms | x5.4 (5.21–5.64) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **51,523** | 7.65 ms | 147 ms | x5.7 (5.57–5.76) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **46,728** | 8.08 ms | 10.76 ms | x6.3 (5.92–6.37) |
| RoadRunner | worker (warm, pipe) | 32 | **35,647** | 10.42 ms | 14.76 ms | x8.2 (8.04–8.35) |
| RoadRunner | worker (warm, pipe) | 12 | **30,640** | 12.41 ms | 15.06 ms | x9.6 (9.36–9.68) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **18,249** | 19.89 ms | 38.37 ms | x16.0 (15.67–16.26) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **17,591** | 21.36 ms | 28.26 ms | x16.6 (16.37–16.87) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **17,326** | 21.13 ms | 38.35 ms | x16.9 (16.57–17.17) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **16,805** | 22.63 ms | 27.42 ms | x17.4 (17.05–17.60) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **16,091** | 20.74 ms | 52.16 ms | x18.2 (17.91–18.40) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **15,459** | 24.64 ms | 34.31 ms | x18.9 (18.62–19.01) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **14,406** | 26.41 ms | 148 ms | x20.3 (19.71–20.60) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **14,294** | 26.64 ms | 124 ms | x20.5 (20.09–20.76) |
| nginx + php-fpm | cold, unix socket | 64 | **13,634** | 27.92 ms | 33.69 ms | x21.5 (21.31–21.61) |
| nginx + php-fpm | cold, unix socket | 32 | **13,506** | 28.31 ms | 31.37 ms | x21.7 (21.08–21.97) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **10,337** | 37.08 ms | 144 ms | x28.3 (28.11–28.70) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **14,294** | x1.06 |
| 32 | nginx + php-fpm | cold, unix socket | **13,506** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **14,406** | x1.06 |
| 64 | nginx + php-fpm | cold, unix socket | **13,634** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 60,358 | 62,611 | x1.04 (1.03–1.06) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 14,294 | 14,406 | x1.01 (1.00–1.02) — tie |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 67,082 | 68,163 | x1.02 (1.00–1.03) — tie |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 17,326 | 18,249 | x1.05 (1.05–1.06) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 15,459 | 16,091 | x1.04 (1.03–1.04) |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 46,728 | 54,365 | x1.16 (1.10–1.19) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 13,506 | 13,634 | x1.01 (0.98–1.02) — tie |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 64,745 | 65,221 | x1.01 (1.00–1.02) — tie |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 16,805 | 17,591 | x1.05 (1.04–1.06) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 103,655 | 102,699 | x0.99 (0.98–0.99) |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-api-items-fast.svg?v=83d6bd6ae8)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 118.3 (1,009) | 158.2 (1,919) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.5 (440) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.8 (449) | - | - | 106.3 (1,047) | 137.1 (2,003) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 86.2 (447) | - | - | 106.4 (1,047) | 137.0 (1,998) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 82.1 (88) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 67.2 (73) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.1 (349) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | - | - | 79.3 (350) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 69.1 (75) | 74.8 (80) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 63.1 (355) | 69.5 (455) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 124.4 (497) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 112.6 (489) | - | - | 141.5 (1,081) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 395.1 (831) | - | - | 862.8 (2,085) | - |
| FrankenPHP | worker (warm, embedded), threads | 149.2 (149) | 159.9 (160) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.8 (1,073) | 126.8 (2,051) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 96.3 (1,073) | 127.4 (2,048) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.6 (482) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.2 (478) | - | - | 113.6 (1,079) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 103.7 (106) | 118.4 (121) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 115.7 (118) | 131.4 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## C5 — HTML Items — `GET /items-fast`

Measurements were interleaved across server arms, sizing numbers, and load levels on the same host. The order rotated between rounds to reduce ordering effects. **PHP procs** is how many PHP processes serve requests, and it provides a resource-use context for each result.

With `spawn_cgi` and `children`, multiple PHP processes serve through one slot. The sizing column makes this configuration comparable with other arms that use one process per slot.

One row's number is not a process count: FrankenPHP runs a single OS process, so its value is how many worker *threads* that process starts. The row names its own unit. The two are compared because both are what the host pays for.

Each chart shows request rate in requests per second, with bars that start at zero for direct visual comparison.

The label on each bar is its throughput factor relative to the fastest server in that chart. The dashed line marks that reference. For example, `x2.5` means the server handled about 1/2.5 of the reference's requests per second. The reference can differ between charts.

The range is the spread of the comparison: the minimum and maximum of the round-paired throughput ratios, converted back to requests per second. Pairing measurements from the same round helps account for host variation during the run; the range describes the comparison rather than either server alone.

If a factor range includes 1.0, the measured range includes equal throughput. The table marks that result **tie** to distinguish it from a comparison whose observed range stays above or below 1.0.

### OPcache on

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-items-fast-on-c64.svg?v=183cdc4382)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-items-fast-on-c128.svg?v=da1e640105)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-items-fast-on-c256.svg?v=e8218e5dff)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-items-fast-on-c384.svg?v=e92bec6e18)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | 10 | **227,273** | 1.22 ms | 10.3 ms | x1.0 |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit) | 8 lanes | **202,775** | 1.74 ms | 4.89 ms | x1.1 (1.08–1.17) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **183,570** | 1.61 ms | 10.32 ms | x1.2 (1.23–1.26) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **173,186** | 1.75 ms | 9.39 ms | x1.3 (1.30–1.36) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **143,239** | 2.37 ms | 6.02 ms | x1.6 (1.57–1.60) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **137,608** | 2.49 ms | 6.86 ms | x1.7 (1.61–1.78) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **128,599** | 0.96 ms | 73.83 ms | x1.8 (1.74–1.77) |
| volucer | embedded_language (warm, in-process, lanes) | 12 lanes | **89,246** | 3.93 ms | 9.38 ms | x2.5 (2.53–2.56) |
| volucer | embedded_prefork (warm, in-process, forked) | 10 | **75,545** | 4.75 ms | 10.69 ms | x3.0 (2.96–3.03) |
| ePHPm | worker (warm, one boot per worker) | 24 threads | **73,997** | 4.95 ms | 9.33 ms | x3.1 (3.03–3.14) |
| ePHPm | worker (warm, one boot per worker) | 16 threads | **73,250** | 5.1 ms | 8.28 ms | x3.1 (3.09–3.12) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **70,284** | 5.42 ms | 15.9 ms | x3.2 (3.15–3.34) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **64,475** | 5.7 ms | 16.94 ms | x3.5 (3.35–3.58) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **55,670** | 5.73 ms | 144 ms | x4.1 (4.04–4.10) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **54,913** | 4.06 ms | 173 ms | x4.1 (4.10–4.18) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **53,962** | 6.08 ms | 34.61 ms | x4.2 (4.15–4.24) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **53,505** | 4.31 ms | 45.56 ms | x4.2 (4.20–4.27) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **44,072** | 9.07 ms | 170 ms | x5.2 (5.08–5.18) |
| volucer | attach (warm, unix relay) | 64 | **43,468** | 8.48 ms | 40.83 ms | x5.2 (5.14–5.33) |
| volucer | attach (warm, unix relay) | 32 | **42,241** | 9.06 ms | 49.97 ms | x5.4 (5.29–5.52) |
| RoadRunner | worker (warm, pipe) | 32 | **25,645** | 14.74 ms | 19.14 ms | x8.9 (8.79–8.90) |
| RoadRunner | worker (warm, pipe) | 12 | **22,695** | 16.85 ms | 19.49 ms | x10.0 (9.86–10.07) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **18,674** | 20.5 ms | 23.87 ms | x12.2 (11.52–12.59) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **18,306** | 20.85 ms | 24.87 ms | x12.4 (12.12–12.76) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 16 lanes | **14,007** | 25.99 ms | 49.72 ms | x16.2 (15.98–16.42) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 lanes | **13,774** | 26.54 ms | 48.22 ms | x16.5 (16.32–16.60) |
| ePHPm | per_request (cold, one PHP thread per request) | 24 threads | **13,653** | 27.67 ms | 35.18 ms | x16.6 (16.48–16.74) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 threads | **13,142** | 28.88 ms | 34.29 ms | x17.3 (17.17–17.31) |
| volucer | embedded_prefork, per_request (cold, in-process) | 16 | **12,936** | 25.69 ms | 63.88 ms | x17.6 (17.37–17.71) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 | **12,819** | 30.22 ms | 42.62 ms | x17.7 (17.60–17.86) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **11,502** | 33.29 ms | 152 ms | x19.8 (19.62–19.88) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **11,274** | 33.72 ms | 180 ms | x20.2 (19.53–20.25) |
| nginx + php-fpm | cold, unix socket | 64 | **10,908** | 34.91 ms | 41.38 ms | x20.8 (20.81–20.92) |
| nginx + php-fpm | cold, unix socket | 32 | **10,879** | 35.16 ms | 38.86 ms | x20.9 (20.48–21.19) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **8,504** | 45.25 ms | 176 ms | x26.7 (26.46–26.73) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **11,502** | x1.06 |
| 32 | nginx + php-fpm | cold, unix socket | **10,879** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **11,274** | x1.03 |
| 64 | nginx + php-fpm | cold, unix socket | **10,908** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 42,241 | 43,468 | x1.03 (1.01–1.04) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 11,502 | 11,274 | x0.98 (0.98–1.00) — tie |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 54,913 | 55,670 | x1.01 (1.01–1.02) |
| volucer | embedded_language, per_request (cold, in-process, lanes) | 12 → 16 lanes | 13,774 | 14,007 | x1.02 (1.01–1.02) |
| volucer | embedded_prefork, per_request (cold, in-process) | 12 → 16 | 12,819 | 12,936 | x1.01 (1.00–1.02) — tie |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 18,674 | 18,306 | x0.98 (0.95–1.03) — tie |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 10,879 | 10,908 | x1.00 (0.98–1.01) — tie |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 53,505 | 53,962 | x1.01 (1.01–1.01) |
| ePHPm | per_request (cold, one PHP thread per request) | 16 → 24 threads | 13,142 | 13,653 | x1.04 (1.03–1.04) |
| ePHPm | worker (warm, one boot per worker) | 16 → 24 threads | 73,250 | 73,997 | x1.01 (0.99–1.02) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory of each deployment, whole process tree](images/benchmarks/benchmarks/benchmarks-memory-items-fast.svg?v=83d6bd6ae8)

| server | model | 4 procs | 8 procs | 10 procs | 12 procs | 16 procs | 24 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | - | - | - | 118.3 (1,009) | 158.2 (1,919) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 93.5 (440) | - | - | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | - | 86.8 (449) | - | - | 106.3 (1,047) | 137.1 (2,003) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | - | 86.2 (447) | - | - | 106.4 (1,047) | 137.0 (1,998) |
| volucer | embedded_language (warm, in-process, lanes), lanes | - | - | - | 82.1 (88) | - | - | - | - |
| volucer | embedded_language + HTTP cache (warm, disk, 85/15 hit), lanes | - | 67.2 (73) | - | - | - | - | - | - |
| volucer | embedded_prefork (warm, in-process, forked) | - | - | 80.1 (349) | - | - | - | - | - |
| volucer | embedded_prefork + HTTP cache (memory per worker, 85/15 hit) | - | - | 79.3 (350) | - | - | - | - | - |
| volucer | embedded_language, per_request (cold, in-process, lanes), lanes | - | - | - | 69.1 (75) | 74.8 (80) | - | - | - |
| volucer | embedded_prefork, per_request (cold, in-process) | - | - | - | 63.1 (355) | 69.5 (455) | - | - | - |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | - | 124.4 (497) | - | - | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | - | 112.6 (489) | - | - | 141.5 (1,081) | - |
| RoadRunner | worker (warm, pipe) | - | - | - | 395.1 (831) | - | - | 862.8 (2,085) | - |
| FrankenPHP | worker (warm, embedded), threads | 149.2 (149) | 159.9 (160) | - | - | - | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | - | - | - | 93.8 (1,073) | 126.8 (2,051) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | - | - | - | 96.3 (1,073) | 127.4 (2,048) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | - | 88.6 (482) | - | - | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | - | 84.2 (478) | - | - | 113.6 (1,079) | - |
| ePHPm | per_request (cold, one PHP thread per request), threads | - | - | - | - | 103.7 (106) | 118.4 (121) | - | - |
| ePHPm | worker (warm, one boot per worker), threads | - | - | - | - | 115.7 (118) | 131.4 (134) | - | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## What was measured

These are the software versions recorded for this benchmark run. Results may differ with other versions or builds. The values come from the run metadata and raw measurements in [`volucer-competition`](https://github.com/sailantis/volucer-competition).

| what | version |
|---|---|
| PHP (CLI) | PHP 8.5.11 (cli) |
| PHP (CGI) | PHP 8.5.11 (cgi-fcgi) |
| PHP (FPM) | PHP 8.5.11 (fpm-fcgi) |
| Volucer | volucer 0.10.0-rc.7 |
| Volucer commit | caecbebb |
| ePHPm | 0.20.1 |
| Swoole | 6.2.3 |
| RoadRunner | 3.0.1 |
| FrankenPHP | v1.13.4 |
| nginx | nginx/1.30.9 (worker_processes 4) |
| Bench app commit | a7d7393 |

Each chart also identifies the host, measurement method, and software versions, so it can be understood independently of this page.
