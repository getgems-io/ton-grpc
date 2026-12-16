# About

This repository contains Rust bindings for tonlibjson and services built on top of it.

## ton-grpc

```bash
docker pull ghcr.io/getgems-io/ton-grpc
docker run --rm -p 50052:50052 ghcr.io/getgems-io/ton-grpc
```

The server waits for the first TON node to finish syncing before it starts
listening. On both mainnet and testnet, the default `tonlibjson` client allows
5 minutes for initial sync, including block proof verification. The `adnl-tcp`
client allows 10 seconds. Use `--ton-ready-timeout` to override the startup
limit. The `--ton-timeout` limit applies to requests after the pool is ready.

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