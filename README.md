# About

This repository contains Rust bindings for tonlibjson and services built on top of it.

## ton-grpc

```bash
docker pull ghcr.io/getgems-io/ton-grpc
docker run --rm -p 50052:50052 ghcr.io/getgems-io/ton-grpc
```

### Pool deadlines

| Flag | TonClientBuilder method | Default | Scope |
| --- | --- | --- | --- |
| `--ton-connect-timeout` | `set_connect_timeout` | 5s | One factory call after the reconnect rate limiter admits it |
| `--ton-route-timeout` | `set_route_timeout` | 1500ms | One attempt waiting for a route, block synchronization or node capacity |
| `--ton-request-timeout` | `set_request_timeout` | 3s | One dispatched node request, including background probes |
| `--ton-timeout` | `set_timeout` | 10s | From the initial Tower call through retries and backoff |

On cold start, `poll_ready` waits up to 10s for the first initialized node.
The overall call timer starts after that wait. Once the pool has been ready,
even an empty pool must recover within the current attempt's route deadline.
Pool and block updates do not reset that deadline.

For an unknown block, the router immediately tries the most up-to-date nodes
with the original request. For a known block that is still syncing, it waits
for an update. A route timeout ends the call without spending a retry token.
Clones share a retry budget.

With the defaults, two attempts can each spend up to 1.5s in the queue and
3s on the node. Including the first retry delay of up to 128ms, that leaves
872ms of the 10s call budget. Retries require a retryable request and an
available token.

Run `moonx ton-client-load:bench` for the local pool and P2C benchmarks. See the
[benchmark guide](crates/ton-client-load/README.md) for Docker workloads and metrics.

## ton-liteserver-client
### Installation
```toml
[dependencies]
ton-liteserver-client = { git = "https://github.com/getgems-io/ton-grpc.git" }
tokio = "1.37"
tower = "0.4"
```

### Usage
See `ton-liteserver-client/examples`
