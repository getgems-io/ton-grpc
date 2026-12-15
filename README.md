# About

This repository contains Rust bindings for tonlibjson and services built on top of it.

## ton-grpc

```bash
docker pull ghcr.io/getgems-io/ton-grpc
docker run --rm -p 50052:50052 ghcr.io/getgems-io/ton-grpc
```

The server waits for the first TON node to finish syncing before it starts
listening. With the `testnet` feature and the default `tonlibjson` client,
this can take several minutes while tonlib verifies block proofs. The startup
limit is 5 minutes for this combination and 10 seconds otherwise.
Use `--ton-ready-timeout 10m` to allow a longer startup. The `--ton-timeout`
limit applies to requests after the pool is ready.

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