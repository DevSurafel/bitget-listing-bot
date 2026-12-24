# Bitget Listing Bot

**A low-latency Rust bot that watches Bitget for a new spot listing and market-sells a preset amount the moment the pair goes live. Runs in safe simulation mode by default.**

[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust)](https://www.rust-lang.org/)
[![Tokio](https://img.shields.io/badge/async-Tokio-blue)](https://tokio.rs/)
[![Bitget API](https://img.shields.io/badge/Bitget-API%20v2-00b0ff)](https://www.bitget.com/api-doc/common/intro)
[![CI](https://github.com/DevSurafel/bitget-listing-bot/actions/workflows/ci.yml/badge.svg)](https://github.com/DevSurafel/bitget-listing-bot/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

> [!CAUTION]
> **Risk disclaimer. Read before use.**
> - This software is **not financial advice**. It is an educational/engineering project.
> - **Use at your own risk.** With `DRY_RUN=false` it places **real market orders** with real funds. Market orders on fresh listings can fill at very bad prices (slippage, thin order books, wild volatility). You can lose money.
> - **Test first.** This bot trades on Bitget (a centralized exchange), not on-chain, so there is no devnet. Its equivalent is the default dry-run mode: run it until you understand exactly what it will do, then try a tiny `COIN_AMOUNT` on a dedicated sub-account before using real size.
> - Check that automated trading is allowed for you under Bitget's terms and your local laws.
> - The software is provided "as is", without warranty of any kind. The author is not responsible for any losses.

---

## Overview

When a token is about to list on Bitget, its spot pair (for example `PAWSUSDT`) is not yet tradable. This bot watches for the pair through two independent channels and, as soon as it is reported **online**, sends one market sell order for the configured quantity of the base coin.

- **WebSocket** (priority): subscribes to the public `ticker` channel for the pair; the first ticker push means trading is live.
- **HTTP polling** (fallback): queries the public symbol-info endpoint every `POLL_INTERVAL_MS` and checks for `status: "online"`.

Whichever fires first wins; atomic flags guarantee at most one order is sent.

## Features

- **Dry-run by default**: with `DRY_RUN` unset or `true`, no authenticated request and no order is ever sent. The bot prints the exact order it *would* place and exits.
- **Config validation**: every variable is checked at startup and all problems are reported together. `--check-config` validates and prints a redacted summary without connecting.
- **Dual detection**: WebSocket ticker stream plus HTTP polling with exponential backoff on errors.
- **Fresh request signing**: HMAC-SHA256 signature computed per request with the timestamp that is actually sent (query string included for GET).
- **Duplicate protection**: atomic `ORDER_EXECUTED` / `ORDER_IN_PROGRESS` flags, a single `clientOid` reused across retries, and a hard cap of 5 live attempts.
- **Balance pre-check**: reads the available balance of the base coin (cached for 5 s) and refuses to sell more than you hold.
- **Business-code aware**: an HTTP 200 with a non-`00000` Bitget code is treated as a failure, not a success.
- **Low latency setup**: pooled keep-alive HTTP client, connection warm-up, `target-cpu=native`, LTO release profile.
- **Safe logging**: credentials are never printed (the API key is shown as its first 6 characters only).
- **Clean shutdown**: exits after the order or on Ctrl+C.

## How it works

```mermaid
flowchart LR
    A[Load .env and validate config] -->|invalid| X[Print all errors, exit 1]
    A --> B[Warm up HTTPS pool]
    B --> C{DRY_RUN?}
    C -->|false| D[Signed balance check]
    C -->|true| E
    D --> E[Start detectors]
    E --> W[WebSocket ticker<br/>wss://ws.bitget.com/v2/ws/public]
    E --> P[HTTP poll<br/>/api/v2/spot/public/symbols]
    W -->|priority channel| M[Main loop]
    P -->|regular channel| M
    M --> O{DRY_RUN?}
    O -->|true| S[Print simulated order, exit]
    O -->|false| L[Balance check, signed POST<br/>/api/v2/spot/trade/place-order]
    L -->|code 00000| Done[Done]
    L -->|error| R[Retry, max 5 attempts]
```

## Tech stack

| Component | Crate |
|-----------|-------|
| Language | Rust 2021 (stable) |
| Async runtime | [tokio](https://tokio.rs/) |
| HTTP | [reqwest](https://docs.rs/reqwest) |
| WebSocket | [tokio-tungstenite](https://docs.rs/tokio-tungstenite) |
| JSON | [serde_json](https://docs.rs/serde_json) |
| Signing | [hmac](https://docs.rs/hmac) + [sha2](https://docs.rs/sha2) + [base64](https://docs.rs/base64) |
| Config | [dotenvy](https://docs.rs/dotenvy) |

## Setup

Prerequisites: Rust ([rustup](https://rustup.rs/)), and for live mode a Bitget account with an API key.

```bash
git clone https://github.com/DevSurafel/bitget-listing-bot.git
cd bitget-listing-bot
cp .env.example .env      # then edit .env
cargo build --release
```

### Environment variables

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `DRY_RUN` | no | `true` | `true/false` (also `1/0`, `yes/no`). Only `false` sends real orders. |
| `TARGET_TOKEN` | yes | | Spot pair to watch, e.g. `PAWSUSDT` (no `_SPBL` suffix in API v2). |
| `COIN_AMOUNT` | yes | | Quantity of the base coin to sell, a plain positive decimal. |
| `BASE_COIN` | no | derived | Coin for the balance check. Derived from pairs ending in USDT, USDC, BTC, ETH or BGB. |
| `POLL_INTERVAL_MS` | no | `50` | Polling interval, 10 to 60000. |
| `BITGET_API_KEY` | live only | | API key. |
| `BITGET_SECRET_KEY` | live only | | API secret. |
| `BITGET_PASSPHRASE` | live only | | API passphrase. |

Recommended API key settings: **Trade permission only, no withdrawals**, IP whitelist, and a sub-account holding only the coins you intend to sell.

## Usage

```bash
# Validate configuration only (no network)
cargo run --release -- --check-config

# Simulation (default): detects the listing and prints the order it would send
cargo run --release

# Live trading: only after testing, with DRY_RUN=false in .env
cargo run --release
```

Example dry run against an already listed pair (real output):

```
⚙️  Mode: DRY RUN (simulation, no orders sent)
🎯 Target: BTCUSDT | sell 0.001 BTC
🔑 API key: <unset>
🚀 Starting Bitget HFT Bot
🔥 Warming up connections and DNS cache...
✅ Connection warmup complete
🔗 Connecting to WebSocket: wss://ws.bitget.com/v2/ws/public
🚨 Token BTCUSDT detected via polling!
🧪 DRY RUN: BTCUSDT detected, would POST https://api.bitget.com/api/v2/spot/trade/place-order
🧪 DRY RUN: order body {"clientOid":"hft-1798009059664","force":"gtc","orderType":"market","side":"sell","size":"0.001","symbol":"BTCUSDT"}
🧪 DRY RUN: no order was sent. Set DRY_RUN=false to trade for real.
🎉 Bot finished successfully.
```

Invalid configuration is rejected up front:

```
❌ Invalid configuration:
   - BITGET_API_KEY is required when DRY_RUN=false
   - BITGET_SECRET_KEY is required when DRY_RUN=false
   - BITGET_PASSPHRASE is required when DRY_RUN=false
```

## Project structure

```
.
├── src/
│   ├── lib.rs        # config + validation, signing, payloads, response parsing (unit-tested)
│   └── main.rs       # runtime: HTTP client, WebSocket listener, poller, order executor
├── tests/fixtures/   # independently computed HMAC test vector
├── .cargo/config.toml  # target-cpu=native for the trading host
├── .github/workflows/ci.yml
├── .env.example
└── Cargo.toml
```

## Tests

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

The 12 unit tests cover config defaults and validation, live-mode credential checks, amount parsing, base-coin derivation, the HMAC signature (checked against an `openssl` generated vector), the order body, symbol and WebSocket detection (using real Bitget v2 message shapes), balance parsing and secret redaction. CI runs build, tests, clippy and a `--check-config` smoke test on every push.

## What's new in v0.2

- Migrated from the decommissioned Bitget v1 API to **API v2** (REST and WebSocket). v1 now answers `code 30032: The V1 API has been decommissioned`, so the previous version could no longer detect anything or trade.
- Fixed request signing: the order signature used to be computed once at startup with a different timestamp from the one sent, so live orders would be rejected.
- Fixed the build: `dotenv` was used but not declared in `Cargo.toml`; replaced with `dotenvy`. Removed unused crates and the unused Node files.
- Fixed the balance check looking up the pair (`PAWSUSDT`) instead of the coin (`PAWS`).
- Fixed the process hanging after a WebSocket-triggered order.
- Added dry-run default, config validation, `--check-config`, retry cap, business-code checks, Ctrl+C handling, unit tests and CI.

## Roadmap

- Optional limit-sell with a price floor to cap slippage
- Query order status by `clientOid` after a timeout
- Structured (JSON) logging and latency histogram

## License

[MIT](LICENSE) © 2025 Surafel Diriba

## Author

**Surafel Diriba**
- GitHub: [@DevSurafel](https://github.com/DevSurafel)
- Portfolio: [devsurafel.github.io](https://devsurafel.github.io/?utm_source=bitget-listing-bot)
