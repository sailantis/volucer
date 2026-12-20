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

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-echo-on-c64.svg?v=226754d00c)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-echo-on-c128.svg?v=76fec43148)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-echo-on-c256.svg?v=4392a08c6a)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-echo-on-c384.svg?v=a460f8d9ac)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **215,439** | 1.45 ms | 5.42 ms | x1.0 |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **212,520** | 1.48 ms | 76.53 ms | x1.0 (0.93–1.07) — tie |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **209,912** | 0.9 ms | 44.27 ms | x1.0 (0.99–1.13) — tie |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **165,197** | 2.1 ms | 5.14 ms | x1.3 (1.26–1.43) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **159,958** | 2.18 ms | 5.18 ms | x1.3 (1.19–1.48) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **151,456** | 1.75 ms | 41.28 ms | x1.4 (1.39–1.58) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **147,584** | 2.3 ms | 9.37 ms | x1.5 (1.42–1.59) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **143,638** | 1.4 ms | 13.62 ms | x1.5 (1.47–1.67) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **137,849** | 2.67 ms | 5.12 ms | x1.6 (1.48–1.72) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **135,855** | 2.79 ms | 4.51 ms | x1.6 (1.56–1.64) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **132,570** | 2.64 ms | 7.11 ms | x1.6 (1.58–1.78) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **120,141** | 1 ms | 75.64 ms | x1.8 (1.75–1.93) |
| volucer | attach (warm, unix relay) | 64 | **95,118** | 3.62 ms | 18.4 ms | x2.3 (2.23–2.47) |
| volucer | attach (warm, unix relay) | 32 | **93,304** | 4.04 ms | 21.67 ms | x2.3 (2.27–2.60) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **71,636** | 5.01 ms | 10.12 ms | x3.0 (2.98–3.08) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **65,013** | 5.57 ms | 10.52 ms | x3.3 (3.26–3.67) |
| RoadRunner | worker (warm, pipe) | 32 | **53,739** | 6.8 ms | 10.95 ms | x4.0 (3.95–4.40) |
| RoadRunner | worker (warm, pipe) | 12 | **42,153** | 8.96 ms | 11.56 ms | x5.1 (5.05–5.59) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **41,548** | 9.05 ms | 44.27 ms | x5.2 (5.08–5.68) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **38,634** | 9.92 ms | 55.13 ms | x5.6 (5.49–6.11) |
| nginx + php-fpm | cold, unix socket | 64 | **38,468** | 9.75 ms | 14.22 ms | x5.6 (5.45–6.18) |
| nginx + php-fpm | cold, unix socket | 32 | **37,595** | 10.13 ms | 12.36 ms | x5.7 (5.52–6.29) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **27,127** | 14.38 ms | 63.97 ms | x7.9 (7.89–8.72) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **38,634** | x1.03 |
| 32 | nginx + php-fpm | cold, unix socket | **37,595** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **41,548** | x1.08 |
| 64 | nginx + php-fpm | cold, unix socket | **38,468** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 93,304 | 95,118 | x1.02 (1.01–1.05) |
| volucer | spawn_cgi (cold, unix, children) | 12 → 32 | 27,127 | 38,634 | x1.42 (1.40–1.44) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 38,634 | 41,548 | x1.08 (1.07–1.08) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 → 32 | 120,141 | 151,456 | x1.26 (1.22–1.27) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 151,456 | 147,584 | x0.97 (0.96–0.99) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 → 32 | 212,520 | 215,439 | x1.01 (0.93–1.07) — tie |
| RoadRunner | worker (warm, pipe) | 12 → 32 | 42,153 | 53,739 | x1.27 (1.26–1.29) |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 71,636 | 65,013 | x0.91 (0.90–0.91) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 37,595 | 38,468 | x1.02 (1.01–1.04) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 143,638 | 132,570 | x0.92 (0.91–0.95) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 → 32 | 165,197 | 159,958 | x0.97 (0.93–1.10) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory against the number of PHP processes](images/benchmarks/benchmarks/benchmarks-memory-echo.svg?v=07841ce7b7)

| server | model | 4 procs | 8 procs | 12 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | 118.2 (1,006) | 157.8 (1,910) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | 94.9 (439) | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | 85.2 (445) | 104.9 (1,038) | 135.6 (1,989) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | 85.8 (443) | 105.2 (1,039) | 135.3 (1,986) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | 129.5 (500) | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | 115.8 (488) | 143.0 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | 390.8 (824) | 867.6 (2,080) | - |
| FrankenPHP | worker (warm, embedded), threads | 148.2 (148) | 161.0 (161) | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | 94.2 (1,065) | 126.5 (2,043) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | 95.7 (1,069) | 126.6 (2,043) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | 90.2 (482) | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | 85.4 (475) | 115.4 (1,072) | - |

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

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-root-on-c64.svg?v=cd70a715b6)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-root-on-c128.svg?v=0c296c981c)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-root-on-c256.svg?v=ced5a6da40)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-root-on-c384.svg?v=c401f0bbd4)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **203,464** | 1.58 ms | 6.34 ms | x1.0 |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **191,253** | 1.7 ms | 6.2 ms | x1.1 (0.99–1.12) — tie |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **183,352** | 1.01 ms | 50.59 ms | x1.1 (1.01–1.20) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **153,872** | 2.25 ms | 5.51 ms | x1.3 (1.17–1.46) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **144,276** | 2.41 ms | 5.93 ms | x1.4 (1.25–1.53) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **124,532** | 2.92 ms | 7.44 ms | x1.6 (1.56–1.72) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **116,136** | 3.24 ms | 5.59 ms | x1.8 (1.58–1.90) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **110,322** | 2.08 ms | 81.57 ms | x1.8 (1.72–1.96) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **108,819** | 3.08 ms | 19.86 ms | x1.9 (1.75–1.97) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **100,934** | 2.03 ms | 21 ms | x2.0 (1.88–2.14) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **98,365** | 3.52 ms | 11.21 ms | x2.1 (1.93–2.18) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **86,116** | 1.41 ms | 105 ms | x2.4 (2.21–2.50) |
| volucer | attach (warm, unix relay) | 64 | **78,366** | 4.46 ms | 22.12 ms | x2.6 (2.46–2.76) |
| volucer | attach (warm, unix relay) | 32 | **72,723** | 5.19 ms | 27.3 ms | x2.8 (2.63–2.95) |
| RoadRunner | worker (warm, pipe) | 32 | **41,190** | 8.9 ms | 13.37 ms | x4.9 (4.62–5.21) |
| RoadRunner | worker (warm, pipe) | 12 | **34,136** | 11.1 ms | 13.69 ms | x6.0 (5.52–6.29) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **28,696** | 13.19 ms | 67.37 ms | x7.1 (6.62–7.47) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **27,112** | 14.13 ms | 76.75 ms | x7.5 (7.03–7.87) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **25,591** | 14.87 ms | 17.9 ms | x8.0 (7.53–8.32) |
| nginx + php-fpm | cold, unix socket | 64 | **24,870** | 15.15 ms | 21.09 ms | x8.2 (7.72–8.58) |
| nginx + php-fpm | cold, unix socket | 32 | **24,551** | 15.55 ms | 17.91 ms | x8.3 (7.77–8.73) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **22,253** | 17.1 ms | 20.75 ms | x9.1 (8.52–9.63) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **19,079** | 20.38 ms | 81.21 ms | x10.7 (9.91–11.15) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **27,112** | x1.10 |
| 32 | nginx + php-fpm | cold, unix socket | **24,551** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **28,696** | x1.15 |
| 64 | nginx + php-fpm | cold, unix socket | **24,870** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 72,723 | 78,366 | x1.08 (1.06–1.08) |
| volucer | spawn_cgi (cold, unix, children) | 12 → 32 | 19,079 | 27,112 | x1.42 (1.41–1.44) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 27,112 | 28,696 | x1.06 (1.05–1.07) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 → 32 | 86,116 | 110,322 | x1.28 (1.27–1.29) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 110,322 | 108,819 | x0.99 (0.98–1.00) — tie |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 → 32 | 191,253 | 203,464 | x1.06 (0.99–1.12) — tie |
| RoadRunner | worker (warm, pipe) | 12 → 32 | 34,136 | 41,190 | x1.21 (1.20–1.22) |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 25,591 | 22,253 | x0.87 (0.85–0.88) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 24,551 | 24,870 | x1.01 (1.01–1.02) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 100,934 | 98,365 | x0.97 (0.96–0.98) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 → 32 | 144,276 | 153,872 | x1.07 (0.92–1.10) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory against the number of PHP processes](images/benchmarks/benchmarks/benchmarks-memory-root.svg?v=07841ce7b7)

| server | model | 4 procs | 8 procs | 12 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | 118.2 (1,006) | 157.8 (1,910) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | 94.9 (439) | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | 85.2 (445) | 104.9 (1,038) | 135.6 (1,989) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | 85.8 (443) | 105.2 (1,039) | 135.3 (1,986) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | 129.5 (500) | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | 115.8 (488) | 143.0 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | 390.8 (824) | 867.6 (2,080) | - |
| FrankenPHP | worker (warm, embedded), threads | 148.2 (148) | 161.0 (161) | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | 94.2 (1,065) | 126.5 (2,043) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | 95.7 (1,069) | 126.6 (2,043) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | 90.2 (482) | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | 85.4 (475) | 115.4 (1,072) | - |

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

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c64.svg?v=346b85145e)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c128.svg?v=a0ae5faaac)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c256.svg?v=0553387bac)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-api-items-fast-on-c384.svg?v=b8852e788b)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **205,261** | 1.53 ms | 6.31 ms | x1.0 |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **196,761** | 1.59 ms | 6.36 ms | x1.0 (0.95–1.07) — tie |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **168,468** | 0.93 ms | 58.06 ms | x1.2 (1.18–1.24) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **156,715** | 2.21 ms | 5.32 ms | x1.3 (1.24–1.40) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **155,228** | 2.23 ms | 5.55 ms | x1.3 (1.22–1.37) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **110,246** | 2.88 ms | 10.74 ms | x1.9 (1.79–1.92) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **96,988** | 3.81 ms | 12.97 ms | x2.1 (2.03–2.17) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **67,747** | 4.63 ms | 111 ms | x3.0 (2.90–3.07) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **66,204** | 3.2 ms | 147 ms | x3.1 (2.99–3.14) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **64,965** | 5.03 ms | 28.99 ms | x3.2 (3.06–3.20) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **64,433** | 3.43 ms | 37.62 ms | x3.2 (3.07–3.26) |
| volucer | attach (warm, unix relay) | 64 | **61,976** | 5.81 ms | 28.79 ms | x3.3 (3.18–3.38) |
| volucer | attach (warm, unix relay) | 32 | **58,997** | 6.48 ms | 35.75 ms | x3.5 (3.33–3.58) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **54,125** | 6.68 ms | 13.19 ms | x3.8 (3.65–3.88) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **51,355** | 7.64 ms | 148 ms | x4.0 (3.84–4.09) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **45,781** | 8.24 ms | 10.91 ms | x4.5 (4.27–4.63) |
| RoadRunner | worker (warm, pipe) | 32 | **35,595** | 10.44 ms | 14.74 ms | x5.8 (5.54–5.91) |
| RoadRunner | worker (warm, pipe) | 12 | **30,185** | 12.6 ms | 15.41 ms | x6.8 (6.67–6.92) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **14,204** | 26.95 ms | 125 ms | x14.5 (13.89–14.79) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **14,196** | 26.81 ms | 151 ms | x14.5 (13.94–14.76) |
| nginx + php-fpm | cold, unix socket | 64 | **13,488** | 28.08 ms | 33.8 ms | x15.2 (14.64–15.36) |
| nginx + php-fpm | cold, unix socket | 32 | **13,457** | 28.35 ms | 31.57 ms | x15.3 (14.73–15.48) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **10,329** | 37.22 ms | 144 ms | x19.9 (19.07–20.48) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **14,204** | x1.06 |
| 32 | nginx + php-fpm | cold, unix socket | **13,457** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **14,196** | x1.05 |
| 64 | nginx + php-fpm | cold, unix socket | **13,488** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 58,997 | 61,976 | x1.05 (1.05–1.07) |
| volucer | spawn_cgi (cold, unix, children) | 12 → 32 | 10,329 | 14,204 | x1.38 (1.35–1.38) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 14,204 | 14,196 | x1.00 (0.99–1.03) — tie |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 → 32 | 51,355 | 66,204 | x1.29 (1.28–1.30) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 66,204 | 67,747 | x1.02 (1.02–1.03) |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 → 32 | 196,761 | 205,261 | x1.04 (0.95–1.07) — tie |
| RoadRunner | worker (warm, pipe) | 12 → 32 | 30,185 | 35,595 | x1.18 (1.17–1.20) |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 45,781 | 54,125 | x1.18 (1.16–1.24) |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 13,457 | 13,488 | x1.00 (1.00–1.01) — tie |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 64,433 | 64,965 | x1.01 (1.00–1.02) — tie |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 → 32 | 156,715 | 155,228 | x0.99 (0.91–1.04) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory against the number of PHP processes](images/benchmarks/benchmarks/benchmarks-memory-api-items-fast.svg?v=07841ce7b7)

| server | model | 4 procs | 8 procs | 12 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | 118.2 (1,006) | 157.8 (1,910) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | 94.9 (439) | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | 85.2 (445) | 104.9 (1,038) | 135.6 (1,989) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | 85.8 (443) | 105.2 (1,039) | 135.3 (1,986) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | 129.5 (500) | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | 115.8 (488) | 143.0 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | 390.8 (824) | 867.6 (2,080) | - |
| FrankenPHP | worker (warm, embedded), threads | 148.2 (148) | 161.0 (161) | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | 94.2 (1,065) | 126.5 (2,043) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | 95.7 (1,069) | 126.6 (2,043) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | 90.2 (482) | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | 85.4 (475) | 115.4 (1,072) | - |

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

![OPcache on at c=64](images/benchmarks/benchmarks/benchmarks-items-fast-on-c64.svg?v=37000921c1)
![OPcache on at c=128](images/benchmarks/benchmarks/benchmarks-items-fast-on-c128.svg?v=b6321e614b)
![OPcache on at c=256](images/benchmarks/benchmarks/benchmarks-items-fast-on-c256.svg?v=fefa9ff59f)
![OPcache on at c=384](images/benchmarks/benchmarks/benchmarks-items-fast-on-c384.svg?v=b5f92274fc)

The **factor** compares each row with the fastest server in the table (`x1.0`). A factor of `x2.5` means about 40% of the reference throughput. The range shows the round-paired comparison; **tie** marks a range that includes 1.0.

| server | model | PHP procs | rps | p50 | p99 | factor (range) |
|---|---|---:|---:|---:|---:|---:|
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 | **181,689** | 1.67 ms | 9 ms | x1.0 |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 32 | **172,077** | 1.78 ms | 9.17 ms | x1.1 (1.02–1.06) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 | **142,542** | 2.4 ms | 6.4 ms | x1.3 (1.23–1.31) |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 32 | **134,516** | 2.52 ms | 6.57 ms | x1.4 (1.29–1.39) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | 12 | **127,977** | 0.95 ms | 73.72 ms | x1.4 (1.35–1.45) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | 12 | **68,984** | 5.53 ms | 16.34 ms | x2.6 (2.48–2.67) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | 12 | **65,104** | 5.73 ms | 17.38 ms | x2.8 (2.70–2.82) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 64 | **55,442** | 5.7 ms | 147 ms | x3.3 (3.17–3.30) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 | **54,632** | 4.04 ms | 175 ms | x3.3 (3.22–3.37) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 64 | **53,960** | 6.11 ms | 34.58 ms | x3.4 (3.26–3.43) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 | **53,450** | 4.14 ms | 45.45 ms | x3.4 (3.29–3.45) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 | **44,162** | 9 ms | 171 ms | x4.1 (3.97–4.20) |
| volucer | attach (warm, unix relay) | 64 | **43,402** | 8.47 ms | 41.33 ms | x4.2 (4.08–4.23) |
| volucer | attach (warm, unix relay) | 32 | **41,479** | 9.23 ms | 50.43 ms | x4.4 (4.28–4.43) |
| RoadRunner | worker (warm, pipe) | 32 | **25,589** | 14.76 ms | 19.26 ms | x7.1 (6.87–7.18) |
| RoadRunner | worker (warm, pipe) | 12 | **22,298** | 17.14 ms | 19.69 ms | x8.1 (7.81–8.24) |
| FrankenPHP | worker (warm, embedded) | 8 threads | **18,268** | 20.77 ms | 24.85 ms | x9.9 (9.62–10.08) |
| FrankenPHP | worker (warm, embedded) | 4 threads | **18,166** | 21.08 ms | 23.99 ms | x10.0 (9.56–10.14) |
| volucer | spawn_cgi (cold, unix, children) | 32 | **11,309** | 33.81 ms | 155 ms | x16.1 (15.26–16.45) |
| volucer | spawn_cgi (cold, unix, children) | 64 | **11,193** | 34.08 ms | 177 ms | x16.2 (15.76–16.34) |
| nginx + php-fpm | cold, unix socket | 64 | **10,892** | 35.01 ms | 41.25 ms | x16.7 (16.13–16.87) |
| nginx + php-fpm | cold, unix socket | 32 | **10,825** | 35.4 ms | 38.85 ms | x16.8 (16.23–16.91) |
| volucer | spawn_cgi (cold, unix, children) | 12 | **8,553** | 45.08 ms | 176 ms | x21.2 (20.56–21.74) |

This table compares the two cold PHP process pools head to head at equal process counts: `spawn_cgi` with `children` and nginx with php-fpm.

| PHP procs | server | model | rps | spawn_cgi ÷ php-fpm |
|---:|---|---|---:|---:|
| 32 | volucer | spawn_cgi (cold, unix, children) | **11,309** | x1.04 |
| 32 | nginx + php-fpm | cold, unix socket | **10,825** | — |
| 64 | volucer | spawn_cgi (cold, unix, children) | **11,193** | x1.03 |
| 64 | nginx + php-fpm | cold, unix socket | **10,892** | — |

The factor is `spawn_cgi` throughput divided by php-fpm throughput at the same process count. Values above 1.0 indicate higher measured throughput for `spawn_cgi`; values below 1.0 indicate higher throughput for php-fpm.

This table compares each arm across each step between consecutive published sizing numbers, so an arm that peaks in the middle is visible as a step of its own. Ratios are paired by measurement round. A ratio above 1.0 indicates higher throughput at the larger number, and below 1.0 higher throughput at the smaller one; a range including 1.0 means the measured rounds also include equal throughput.

| server | model | step (PHP procs) | rps at smaller | rps at larger | larger/smaller (range) |
|---|---|---|---:|---:|---:|
| volucer | attach (warm, unix relay) | 32 → 64 | 41,479 | 43,402 | x1.05 (1.03–1.05) |
| volucer | spawn_cgi (cold, unix, children) | 12 → 32 | 8,553 | 11,309 | x1.32 (1.31–1.35) |
| volucer | spawn_cgi (cold, unix, children) | 32 → 64 | 11,309 | 11,193 | x0.99 (0.96–1.01) — tie |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 12 → 32 | 44,162 | 54,632 | x1.24 (1.22–1.26) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | 32 → 64 | 54,632 | 55,442 | x1.01 (1.00–1.02) — tie |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | 12 → 32 | 181,689 | 172,077 | x0.95 (0.94–0.98) |
| RoadRunner | worker (warm, pipe) | 12 → 32 | 22,298 | 25,589 | x1.15 (1.13–1.15) |
| FrankenPHP | worker (warm, embedded) | 4 → 8 threads | 18,166 | 18,268 | x1.01 (0.99–1.02) — tie |
| nginx + php-fpm | cold, unix socket | 32 → 64 | 10,825 | 10,892 | x1.01 (1.00–1.01) — tie |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | 32 → 64 | 53,450 | 53,960 | x1.01 (1.00–1.02) — tie |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | 12 → 32 | 142,542 | 134,516 | x0.94 (0.92–1.02) — tie |

## What it costs in memory

Memory is measured after the run across the full process tree. The table reports **Proportional set size (PSS)** in MiB. PSS apportions each shared memory page among the processes that use it, making it useful for comparing deployments with different process models.

RSS is shown in parentheses for reference. Summed across processes, RSS counts shared pages once for every process that maps them, while PSS divides their contribution among those processes.

![Proportional memory against the number of PHP processes](images/benchmarks/benchmarks/benchmarks-memory-items-fast.svg?v=07841ce7b7)

| server | model | 4 procs | 8 procs | 12 procs | 32 procs | 64 procs |
|---|---|---:|---:|---:|---:|---:|
| volucer | attach (warm, unix relay) | - | - | - | 118.2 (1,006) | 157.8 (1,910) |
| volucer | attach + HTTP cache (warm, disk, 85/15 hit) | - | - | 94.9 (439) | - | - |
| volucer | spawn_cgi (cold, unix, children) | - | - | 85.2 (445) | 104.9 (1,038) | 135.6 (1,989) |
| volucer | spawn_cgi (cold, unix, children) + cache (disk, 85/15 hit) | - | - | 85.8 (443) | 105.2 (1,039) | 135.3 (1,986) |
| volucer -> Swoole | upstream (warm origin, HTTP hop) | - | - | 129.5 (500) | - | - |
| volucer -> Swoole | upstream + HTTP cache (warm, disk, 85/15 hit) | - | - | 115.8 (488) | 143.0 (1,064) | - |
| RoadRunner | worker (warm, pipe) | - | - | 390.8 (824) | 867.6 (2,080) | - |
| FrankenPHP | worker (warm, embedded), threads | 148.2 (148) | 161.0 (161) | - | - | - |
| nginx + php-fpm | cold, unix socket | - | - | - | 94.2 (1,065) | 126.5 (2,043) |
| nginx + php-fpm | cold, unix socket, fastcgi_cache (85/15 hit) | - | - | - | 95.7 (1,069) | 126.6 (2,043) |
| nginx -> Swoole | proxy_pass (warm origin, HTTP hop) | - | - | 90.2 (482) | - | - |
| nginx -> Swoole | proxy_cache (warm origin, 85/15 hit) | - | - | 85.4 (475) | 115.4 (1,072) | - |

Each value is PSS in MiB; RSS in MiB is shown in parentheses.

## What was measured

These are the software versions recorded for this benchmark run. Results may differ with other versions or builds. The values come from the run metadata and raw measurements in [`volucer-competition`](https://github.com/sailantis/volucer-competition).

| what | version |
|---|---|
| PHP (CLI) | PHP 8.5.11 (cli) |
| PHP (CGI) | PHP 8.5.11 (cgi-fcgi) |
| PHP (FPM) | PHP 8.5.11 (fpm-fcgi) |
| Volucer | volucer 0.10.0-rc.2 |
| Volucer commit | 94c35da5 |
| Swoole | 6.2.3 |
| RoadRunner | 3.0.1 |
| FrankenPHP | v1.13.4 |
| nginx | nginx/1.30.9 (worker_processes 4) |
| Bench app commit | a7d7393 |

Each chart also identifies the host, measurement method, and software versions, so it can be understood independently of this page.
