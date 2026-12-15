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
| `--ton-route-timeout` | `set_route_timeout` | 10s | One attempt waiting for discovery, a syncing block or node capacity |
| `--ton-request-timeout` | `set_request_timeout` | 3s | One dispatched node request, including background probes |
| `--ton-timeout` | `set_timeout` | 10s | From the initial Tower call through retries and backoff |

Initial readiness can wait up to the route deadline before the overall call timer
starts. That wait counts against the first attempt's route deadline. Changes to
the pool or block ranges do not reset it. A route timeout ends the request
without spending a retry token. Clones share a retry budget.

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
