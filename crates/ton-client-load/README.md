# TON client benchmarks

Run the following moon tasks from the workspace root. They use Cargo's
optimized bench profile and a custom harness on stable Rust. Cargo runs
offline, so cache the Rust dependencies first.

| Command | Workload |
| --- | --- |
| `moonx ton-client-load:bench` | Synthetic pool and isolated P2C benchmarks |
| `moonx ton-client-load:bench-pool` | Eight in-process nodes and 32 callers |
| `moonx ton-client-load:bench-p2c` | Tower P2C construction and reuse with 1, 8 and 32 endpoints |
| `moonx ton-client-load:load-docker` | One shared ADNL/TCP LiteServer |
| `moonx ton-client-load:load-docker-pair` | One and two ADNL/TCP LiteServers on the same chain |
| `moonx ton-client-load:load-docker-asymmetric` | Two ADNL/TCP LiteServers with 1 and 0.25 CPU |
| `moonx ton-client-load:load-docker-trio` | Three ADNL/TCP LiteServers with 1, 1 and 0.25 CPU |
| `moonx ton-client-load:load-docker-tonlibjson` | The same three CPU limits with the tonlibjson backend |

## Reading the output

Each CSV row reports the scenario, completed calls, calls per second,
process CPU percentage (100% per core), CPU nanoseconds per call and
nearest-rank p95 and p99 latency in nanoseconds. CPU includes background
client work and native tonlib threads. Docker CPU is outside the measurement.
Call latency includes retries and excludes gaps between paced batches.

## Synthetic workloads

The pool uses the real client builder, discovery, routing and retry policy.
A local transport serves a one-block chain. The cold phase includes a 200 ms
connection delay. After warmup, the pool runs serial, parallel and paced
traffic. The paced phase targets 102,400 calls/s. The last three phases
set all nodes to 1 ms latency, slow seven to 10 ms and restore all to 1 ms
without rebuilding the pool.

The P2C microbenchmark runs 50,000 calls per configuration. Each endpoint
is always ready with equal load. The fresh case constructs a service list
and a Tower balancer per call. The reuse case keeps a warmed balancer.

## Docker workloads

Start Docker and initialize the TON submodules. The tonlibjson task also
builds the native library. Run one task at a time. The single-server task
locks and reuses the shared MyLocalTon network. Multi-server tasks create
a temporary chain and clean up its containers on exit.

The pair workload alternates pool sizes in the order 1, 2, 2, 1, 1, 2.
CPU-limited workloads first probe each server separately, then run three
rounds on a warmed pool. Each round measures 4,096 serial calls, 131,072
parallel calls and 65,536 paced calls targeting 25,600 calls/s.

Per-server counters record foreground adapter attempts, including retries.
Discovery probes run in separate tasks. Routing may exclude lagging nodes.
Tonlib can combine concurrent `sync()` calls into a shared block proof check,
so client throughput can differ from the rate of network queries.
