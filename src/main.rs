use futures_util::{SinkExt, StreamExt};
use hft_bot::{
    available_balance, is_success_code, market_sell_body, redact, sign_request, symbol_is_online,
    ws_ticker_update_for, Config,
};
use reqwest::{Client, ClientBuilder};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex};
use tokio::time::{sleep, Duration};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};

// Endpoint constants (Bitget spot v2; the v1 API has been decommissioned)
const API_BASE_URL: &str = "https://api.bitget.com";
const WS_URL: &str = "wss://ws.bitget.com/v2/ws/public";
const BALANCE_PATH: &str = "/api/v2/spot/account/assets";
const ORDER_PATH: &str = "/api/v2/spot/trade/place-order";
const SYMBOLS_PATH: &str = "/api/v2/spot/public/symbols";
const TIME_PATH: &str = "/api/v2/public/time";

/// Stop retrying after this many failed live order attempts.
const MAX_ORDER_ATTEMPTS: u32 = 5;

static ORDER_EXECUTED: AtomicBool = AtomicBool::new(false);
static ORDER_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static ORDER_ATTEMPTS: AtomicU32 = AtomicU32::new(0);

struct BalanceCache {
    timestamp: Instant,
    balance: f64,
}

struct Bot {
    cfg: Config,
    client: Client,
    symbol: String,
    order_body: String,
    balance_path: String,
    balance_cache: Mutex<Option<BalanceCache>>,
}

fn now_millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_millis()
        .to_string()
}

impl Bot {
    fn signed(&self, req: reqwest::RequestBuilder, method: &str, path: &str, body: &str) -> reqwest::RequestBuilder {
        // Sign with the same timestamp that is sent. Bitget rejects stale or
        // mismatched timestamps, so the signature must be computed per request.
        let ts = now_millis();
        let sig = sign_request(&self.cfg.secret_key, &ts, method, path, body);
        req.header("Content-Type", "application/json")
            .header("ACCESS-KEY", &self.cfg.api_key)
            .header("ACCESS-SIGN", sig)
            .header("ACCESS-TIMESTAMP", ts)
            .header("ACCESS-PASSPHRASE", &self.cfg.passphrase)
    }

    /// Available balance of the base coin, cached for 5 seconds.
    async fn check_balance(&self) -> Option<f64> {
        if let Some(cached) = &*self.balance_cache.lock().await {
            if cached.timestamp.elapsed() < Duration::from_secs(5) {
                return Some(cached.balance);
            }
        }

        // The query string is part of the signed request path.
        let req = self.client.get(format!("{}{}", API_BASE_URL, self.balance_path));
        let resp = self
            .signed(req, "GET", &self.balance_path, "")
            .timeout(Duration::from_secs(3))
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                let json: Value = r.json().await.ok()?;
                if !is_success_code(&json) {
                    eprintln!("❌ Balance request rejected: {}", json["msg"]);
                    return None;
                }
                let balance = available_balance(&json, &self.cfg.base_coin)?;
                *self.balance_cache.lock().await = Some(BalanceCache {
                    timestamp: Instant::now(),
                    balance,
                });
                Some(balance)
            }
            Ok(r) => {
                eprintln!("❌ Failed to fetch balance: HTTP {}", r.status());
                None
            }
            Err(e) => {
                eprintln!("❌ Failed to fetch balance: {}", e);
                None
            }
        }
    }

    /// Places (or, in dry-run mode, simulates) the market sell order.
    async fn execute_sell_order(&self, detected: &str) -> bool {
        if ORDER_EXECUTED.load(Ordering::SeqCst) {
            return true;
        }
        if ORDER_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }

        if self.cfg.dry_run {
            println!("🧪 DRY RUN: {} detected, would POST {}{}", detected, API_BASE_URL, ORDER_PATH);
            println!("🧪 DRY RUN: order body {}", self.order_body);
            println!("🧪 DRY RUN: no order was sent. Set DRY_RUN=false to trade for real.");
            ORDER_EXECUTED.store(true, Ordering::SeqCst);
            ORDER_IN_PROGRESS.store(false, Ordering::SeqCst);
            return true;
        }

        let attempt = ORDER_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
        let start_time = Instant::now();
        let amount: f64 = self.cfg.coin_amount.parse().unwrap_or(0.0);

        if let Some(avail) = self.check_balance().await {
            if avail < amount {
                println!("⚠️ Insufficient balance: {} available, {} requested", avail, amount);
                ORDER_IN_PROGRESS.store(false, Ordering::SeqCst);
                return false;
            }
        }

        println!("⏱ Preparation time: {:?} (attempt {}/{})", start_time.elapsed(), attempt, MAX_ORDER_ATTEMPTS);
        let request_start = Instant::now();

        let req = self.client.post(format!("{}{}", API_BASE_URL, ORDER_PATH));
        let response = self
            .signed(req, "POST", ORDER_PATH, &self.order_body)
            .body(self.order_body.clone())
            .timeout(Duration::from_millis(800))
            .send()
            .await;

        println!("⏱ Sell order request latency: {:?}", request_start.elapsed());

        let ok = match response {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_else(|_| "Unknown error".to_string());
                println!("📊 Response Status: {} | {}", status, text);
                // Bitget can answer HTTP 200 with a non-zero business code.
                let code_ok = serde_json::from_str::<Value>(&text)
                    .map(|v| is_success_code(&v))
                    .unwrap_or(false);
                if status.is_success() && code_ok {
                    ORDER_EXECUTED.store(true, Ordering::SeqCst);
                    println!("✅ SELL ORDER PLACED FOR {}", self.symbol);
                    true
                } else {
                    println!("❌ API ERROR: {}", text);
                    false
                }
            }
            Err(e) => {
                println!("❌ REQUEST FAILED: {}", e);
                false
            }
        };
        ORDER_IN_PROGRESS.store(false, Ordering::SeqCst);
        ok
    }
}

/// HTTP polling fallback on the public symbol-info endpoint.
async fn poll_token_status(bot: Arc<Bot>, tx: mpsc::Sender<String>) {
    let endpoint = format!("{}{}?symbol={}", API_BASE_URL, SYMBOLS_PATH, bot.cfg.target_token);
    let base = bot.cfg.poll_interval_ms;
    let mut backoff = base;

    while !ORDER_EXECUTED.load(Ordering::SeqCst) {
        match bot.client.get(&endpoint).timeout(Duration::from_millis(800)).send().await {
            Ok(resp) => {
                if let Ok(json_resp) = resp.json::<Value>().await {
                    backoff = base;
                    if symbol_is_online(&json_resp, &bot.cfg.target_token) {
                        println!("🚨 Token {} detected via polling!", bot.cfg.target_token);
                        let _ = tx.try_send(bot.cfg.target_token.clone());
                    }
                }
            }
            Err(e) => {
                println!("Polling error: {}. Retrying with backoff...", e);
                backoff = (backoff * 2).min(base.max(500));
            }
        }
        sleep(Duration::from_millis(backoff)).await;
    }
}

/// WebSocket ticker listener with auto-reconnect.
async fn listen_websocket(token: String, tx: mpsc::Sender<String>) {
    println!("🔗 Connecting to WebSocket: {}", WS_URL);
    let subscribe_msg = serde_json::json!({
        "op": "subscribe",
        "args": [{ "instType": "SPOT", "channel": "ticker", "instId": token }]
    })
    .to_string();

    while !ORDER_EXECUTED.load(Ordering::SeqCst) {
        let (ws_stream, _) = match connect_async(WS_URL).await {
            Ok(s) => s,
            Err(e) => {
                println!("❌ WebSocket connection failed: {}. Retrying in 1s...", e);
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        println!("✅ WebSocket connected!");
        let (mut ws_write, mut ws_read) = ws_stream.split();

        if let Err(e) = ws_write.send(Message::Text(subscribe_msg.clone())).await {
            println!("❌ Failed to subscribe: {}. Reconnecting...", e);
            sleep(Duration::from_secs(1)).await;
            continue;
        }

        // Bitget expects the plain string "ping" at least every 30 seconds.
        let ping_task = tokio::spawn(async move {
            while !ORDER_EXECUTED.load(Ordering::SeqCst) {
                if let Err(e) = ws_write.send(Message::Text("ping".into())).await {
                    println!("❌ Failed to send ping: {}", e);
                    return;
                }
                sleep(Duration::from_secs(15)).await;
            }
        });

        while let Some(message) = ws_read.next().await {
            if ORDER_EXECUTED.load(Ordering::SeqCst) {
                break;
            }
            match message {
                Ok(Message::Text(text)) => {
                    if let Some(inst_id) = ws_ticker_update_for(&text, &token) {
                        println!("🚨 TARGET TOKEN DETECTED via WebSocket: {}", inst_id);
                        let _ = tx.try_send(inst_id);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    println!("WebSocket error: {}. Reconnecting...", e);
                    break;
                }
            }
        }
        ping_task.abort();
    }
}

/// Opens pooled connections to the API host so the first order skips TLS setup.
async fn warm_up_connections(client: &Client) {
    println!("🔥 Warming up connections and DNS cache...");
    let _ = client
        .get(format!("{}{}", API_BASE_URL, TIME_PATH))
        .send()
        .await;
    println!("✅ Connection warmup complete");
}

fn print_help() {
    println!(
        "hft-bot: Bitget new-listing sell bot\n\n\
         USAGE: hft-bot [--check-config] [--help]\n\n\
         Configuration comes from environment variables or a .env file (see .env.example).\n\
         DRY_RUN defaults to true: nothing is sent to the exchange until you set DRY_RUN=false.\n\n\
         --check-config   validate configuration, print a redacted summary and exit\n\
         --help           show this message"
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if let Some(bad) = args.iter().find(|a| *a != "--check-config") {
        eprintln!("Unknown argument: {}\n", bad);
        print_help();
        std::process::exit(2);
    }

    dotenvy::dotenv().ok();

    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(errors) => {
            eprintln!("❌ Invalid configuration:");
            for e in errors {
                eprintln!("   - {}", e);
            }
            eprintln!("See .env.example for the expected variables.");
            std::process::exit(1);
        }
    };

    let mode = if cfg.dry_run { "DRY RUN (simulation, no orders sent)" } else { "LIVE TRADING" };
    println!("⚙️  Mode: {}", mode);
    println!("🎯 Target: {} | sell {} {}", cfg.formatted_symbol(), cfg.coin_amount, cfg.base_coin);
    println!("🔑 API key: {}", redact(&cfg.api_key));
    if args.iter().any(|a| a == "--check-config") {
        println!("✅ Configuration is valid.");
        return;
    }
    if !cfg.dry_run {
        println!("⚠️  LIVE MODE: a real market sell order will be placed on detection.");
    }

    let client = ClientBuilder::new()
        .tcp_keepalive(Some(Duration::from_secs(60)))
        .timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(10)
        .build()
        .expect("Failed to build HTTP client");

    let bot = Arc::new(Bot {
        symbol: cfg.formatted_symbol(),
        order_body: market_sell_body(
            &cfg.formatted_symbol(),
            &cfg.coin_amount,
            &format!("hft-{}", now_millis()),
        ),
        balance_path: format!("{}?coin={}", BALANCE_PATH, cfg.base_coin),
        cfg,
        client,
        balance_cache: Mutex::new(None),
    });

    println!("🚀 Starting Bitget HFT Bot");
    warm_up_connections(&bot.client).await;

    if !bot.cfg.dry_run {
        println!("🔐 Checking authentication...");
        match bot.check_balance().await {
            Some(b) => println!("✅ Authentication successful. Available {}: {}", bot.cfg.base_coin, b),
            None => println!("⚠️ Could not read {} balance. Check API credentials and permissions.", bot.cfg.base_coin),
        }
    }

    let (tx, mut rx) = mpsc::channel::<String>(32);
    let (priority_tx, mut priority_rx) = mpsc::channel::<String>(8);

    let token = bot.cfg.target_token.clone();
    tokio::spawn(listen_websocket(token, priority_tx));
    tokio::spawn(poll_token_status(bot.clone(), tx));

    // WebSocket detections are served first; polling is the fallback.
    loop {
        let detected = tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                println!("🛑 Interrupted, shutting down.");
                break;
            }
            Some(s) = priority_rx.recv() => s,
            Some(s) = rx.recv() => s,
            else => break,
        };

        if bot.execute_sell_order(&detected).await {
            println!("🎉 Bot finished successfully.");
            break;
        }
        if ORDER_ATTEMPTS.load(Ordering::SeqCst) >= MAX_ORDER_ATTEMPTS {
            eprintln!("❌ Giving up after {} failed order attempts.", MAX_ORDER_ATTEMPTS);
            ORDER_EXECUTED.store(true, Ordering::SeqCst); // stops background tasks
            std::process::exit(1);
        }
        println!("🔄 Retrying sell order...");
        sleep(Duration::from_millis(100)).await;
    }

    ORDER_EXECUTED.store(true, Ordering::SeqCst);
    println!("🏁 Bot execution complete");
}
