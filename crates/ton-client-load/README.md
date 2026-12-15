# Local pool load test

Run `moonx ton-client-load:load` with the workspace dependencies cached. The task
builds in release mode and runs offline. It prints CSV rows with process CPU
time, throughput and nearest-rank latencies. Any request failure aborts the run.

The harness exercises `TonClientBuilder` with default retries, discovery, routing,
node limits and P2C. Eight in-process transports serve the same one-block chain.
There is no network, Docker, gRPC or serialization overhead. Four Tokio worker
threads run closed-loop clients, each issuing one `Sync` at a time. CPU of 100%
means one full core. CPU per request includes all threads and background work.
The timer covers the scenario, excluding compilation and percentile calculation.

* Cold start runs 32 requests while all factories take 200 ms to connect.
* After 8,192 warmup requests, the serial and parallel cases run 100,000 and
  262,144 requests respectively with no transport delay. Parallel uses 32 clients.
* Healthy, degraded and recovered each run 8,192 requests from 32 clients on
  the same pool. All nodes sleep for 1 ms when healthy and recovered. During
  degradation seven sleep for 10 ms and one stays at 1 ms. Timer granularity
  and scheduling add to these delays.
* The isolated P2C cases use 50,000 calls per configuration. Each endpoint
  is always ready with constant load. Fresh includes the service list, construction,
  first readiness poll, dispatch and drop. Reuse starts with a warmed balancer.
  The difference estimates the cost of rebuilding on every request. Real node
  cloning and dynamic routing can change this cost.

## Reproduce the baselines

From the repository root, copy only the harness into each local archive.
Keep separate build directories and run one benchmark at a time.

```bash
work=$(mktemp -d)
for rev in b8556d7 da726dd; do
    mkdir "$work/$rev"
    git archive "$rev" Cargo.toml Cargo.lock rust-toolchain.toml .moon .prototools moon.yml crates |
        tar -x -C "$work/$rev"
    cp -R crates/ton-client-load "$work/$rev/crates/"
    (cd "$work/$rev" && moonx ton-client-load:load)
done
moonx ton-client-load:load
```

## Local results on 2026-12-15

macOS arm64, Rust 1.100, Tower 0.5.3. Each value is the median of three
separate process runs. The order rotated each round. The two references are
`b8556d7` (parent of `da726dd`) and `da726dd` (parent of `2da58c3`).
Current includes the local changes on top of `f809def`.

| Revision | Scenario | Requests/s | CPU % | CPU µs/req | p95 µs | p99 µs |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| b8556d7 | cold | 158 | 337.0 | 21371.906 | 202925.541 | 202930.000 |
| da726dd | cold | 158 | 336.3 | 21339.531 | 202929.250 | 202942.000 |
| current | cold | 158 | 1.1 | 67.000 | 202934.375 | 202936.500 |
| b8556d7 | serial | 337,128 | 100.0 | 2.965 | 3.500 | 3.583 |
| da726dd | serial | 306,252 | 100.0 | 3.263 | 3.833 | 3.917 |
| current | serial | 296,347 | 100.7 | 3.399 | 4.000 | 4.292 |
| b8556d7 | parallel | 213,903 | 335.9 | 15.686 | 500.292 | 912.917 |
| da726dd | parallel | 206,212 | 336.2 | 15.916 | 517.791 | 978.042 |
| current | parallel | 209,945 | 385.7 | 17.910 | 33.166 | 48.625 |
| b8556d7 | healthy | 14,082 | 24.9 | 17.364 | 2513.916 | 2550.250 |
| da726dd | healthy | 14,216 | 25.1 | 17.649 | 2509.417 | 2556.708 |
| current | healthy | 14,000 | 28.4 | 20.297 | 2557.416 | 2610.916 |
| b8556d7 | degraded | 3,343 | 5.4 | 16.014 | 11538.958 | 11592.709 |
| da726dd | degraded | 3,335 | 5.5 | 16.703 | 11559.917 | 11684.625 |
| current | degraded | 3,361 | 6.9 | 20.383 | 11555.708 | 11614.833 |
| b8556d7 | recovered | 14,091 | 24.4 | 17.405 | 2508.042 | 2555.375 |
| da726dd | recovered | 14,040 | 25.0 | 17.867 | 2511.875 | 2555.500 |
| current | recovered | 14,336 | 29.2 | 20.386 | 2554.500 | 2614.209 |

Cold start took about 203 ms in all versions. Waiting consumed 1.1% CPU
in the current pool and over 330% in both references. With immediate responses,
parallel p99 fell by about 95%. Parallel throughput ranges overlapped
(201–234k requests/s current, 203–215k and 206–213k for the references).
The current pool used 12–14% more CPU per parallel request and delivered
3–12% fewer serial requests/s. With delayed nodes, transport time dominated.
Throughput recovered after the slowdown and p99 returned to about 2.6 ms.

### Isolated P2C cost

| Candidates | Reuse CPU µs/req | Fresh CPU µs/req | Extra CPU µs/req |
| ---: | ---: | ---: | ---: |
| 1 | 0.117 | 0.292 | 0.175 |
| 8 | 0.130 | 1.229 | 1.099 |
| 32 | 0.133 | 4.034 | 3.901 |

A reused P2C sees a fixed list here. Production candidates depend on the block,
node readiness and registry changes. All three revisions create a P2C per
request, so this cost alone cannot explain differences between revisions.
