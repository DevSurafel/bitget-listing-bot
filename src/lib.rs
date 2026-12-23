//! Core, network-free building blocks of the Bitget listing sniper:
//! configuration loading and validation, request signing, order payloads
//! and parsing of exchange messages. Everything here is unit-tested.

use base64::{engine::general_purpose, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::fmt;

type HmacSha256 = Hmac<Sha256>;

/// Quote currencies recognised when deriving the base coin from a pair.
pub const KNOWN_QUOTES: [&str; 5] = ["USDT", "USDC", "BTC", "ETH", "BGB"];

/// Default fallback polling interval in milliseconds.
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 50;

/// Validated runtime configuration.
#[derive(Clone)]
pub struct Config {
    pub api_key: String,
    pub secret_key: String,
    pub passphrase: String,
    /// Trading pair, e.g. `PAWSUSDT`.
    pub target_token: String,
    /// Base coin whose balance is checked, e.g. `PAWS`.
    pub base_coin: String,
    /// Quantity to sell, kept as the validated decimal string sent to the API.
    pub coin_amount: String,
    /// When true (the default) no authenticated request and no order is ever sent.
    pub dry_run: bool,
    pub poll_interval_ms: u64,
}

impl fmt::Debug for Config {
    // Never print credentials, even in debug output.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("api_key", &redact(&self.api_key))
            .field("secret_key", &"<redacted>")
            .field("passphrase", &"<redacted>")
            .field("target_token", &self.target_token)
            .field("base_coin", &self.base_coin)
            .field("coin_amount", &self.coin_amount)
            .field("dry_run", &self.dry_run)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .finish()
    }
}

impl Config {
    /// Bitget v2 spot symbol, e.g. `PAWSUSDT` (v1 used a `_SPBL` suffix).
    pub fn formatted_symbol(&self) -> String {
        self.target_token.clone()
    }

    /// Load from process environment variables.
    pub fn from_env() -> Result<Self, Vec<String>> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Load from any key lookup. Returns every validation problem at once.
    pub fn from_lookup<F: Fn(&str) -> Option<String>>(get: F) -> Result<Self, Vec<String>> {
        let mut errors = Vec::new();
        let val = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());

        let dry_run = match val("DRY_RUN") {
            None => true,
            Some(v) => match parse_bool(&v) {
                Some(b) => b,
                None => {
                    errors.push(format!("DRY_RUN must be true/false, got '{}'", v));
                    true
                }
            },
        };

        let target_token = match val("TARGET_TOKEN") {
            None => {
                errors.push("TARGET_TOKEN is required (e.g. PAWSUSDT)".into());
                String::new()
            }
            Some(t) => {
                let t = t.to_uppercase();
                if !t.chars().all(|c| c.is_ascii_alphanumeric()) || t.len() < 4 || t.len() > 30 {
                    errors.push(format!(
                        "TARGET_TOKEN must be 4-30 letters/digits like PAWSUSDT, got '{}'",
                        t
                    ));
                }
                t
            }
        };

        let base_coin = match val("BASE_COIN") {
            Some(b) => b.to_uppercase(),
            None => match derive_base_coin(&target_token) {
                Some(b) => b,
                None => {
                    if !target_token.is_empty() {
                        errors.push(format!(
                            "could not derive the base coin from '{}'; set BASE_COIN",
                            target_token
                        ));
                    }
                    String::new()
                }
            },
        };

        let coin_amount = match val("COIN_AMOUNT") {
            None => {
                errors.push("COIN_AMOUNT is required (quantity of the base coin to sell)".into());
                String::new()
            }
            Some(a) => {
                if let Err(e) = validate_amount(&a) {
                    errors.push(format!("COIN_AMOUNT {}", e));
                }
                a
            }
        };

        let poll_interval_ms = match val("POLL_INTERVAL_MS") {
            None => DEFAULT_POLL_INTERVAL_MS,
            Some(p) => match p.parse::<u64>() {
                Ok(n) if (10..=60_000).contains(&n) => n,
                _ => {
                    errors.push(format!(
                        "POLL_INTERVAL_MS must be an integer between 10 and 60000, got '{}'",
                        p
                    ));
                    DEFAULT_POLL_INTERVAL_MS
                }
            },
        };

        let api_key = val("BITGET_API_KEY").unwrap_or_default();
        let secret_key = val("BITGET_SECRET_KEY").unwrap_or_default();
        let passphrase = val("BITGET_PASSPHRASE").unwrap_or_default();
        if !dry_run {
            for (name, v) in [
                ("BITGET_API_KEY", &api_key),
                ("BITGET_SECRET_KEY", &secret_key),
                ("BITGET_PASSPHRASE", &passphrase),
            ] {
                if v.is_empty() {
                    errors.push(format!("{} is required when DRY_RUN=false", name));
                } else if v.starts_with("your_") {
                    errors.push(format!("{} still holds the .env.example placeholder", name));
                }
            }
        }

        if errors.is_empty() {
            Ok(Config {
                api_key,
                secret_key,
                passphrase,
                target_token,
                base_coin,
                coin_amount,
                dry_run,
                poll_interval_ms,
            })
        } else {
            Err(errors)
        }
    }

    /// True when all three API credentials are present.
    pub fn has_credentials(&self) -> bool {
        !self.api_key.is_empty() && !self.secret_key.is_empty() && !self.passphrase.is_empty()
    }
}

/// Parse common boolean spellings.
pub fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Validate a positive decimal quantity string.
pub fn validate_amount(a: &str) -> Result<f64, String> {
    let ok_chars = !a.is_empty()
        && a.chars().all(|c| c.is_ascii_digit() || c == '.')
        && a.matches('.').count() <= 1
        && a != ".";
    if !ok_chars {
        return Err(format!("must be a plain positive decimal number, got '{}'", a));
    }
    match a.parse::<f64>() {
        Ok(n) if n > 0.0 && n.is_finite() => Ok(n),
        _ => Err(format!("must be greater than zero, got '{}'", a)),
    }
}

/// `PAWSUSDT` -> `PAWS`. Returns None if no known quote suffix matches.
pub fn derive_base_coin(pair: &str) -> Option<String> {
    let pair = pair.to_uppercase();
    KNOWN_QUOTES
        .iter()
        .filter(|q| pair.len() > q.len() && pair.ends_with(*q))
        .map(|q| pair[..pair.len() - q.len()].to_string())
        .next()
}

/// Bitget HMAC-SHA256 signature: base64(hmac(secret, ts + METHOD + path + body)).
pub fn sign_request(secret: &str, timestamp: &str, method: &str, path: &str, body: &str) -> String {
    let message = format!("{}{}{}{}", timestamp, method, path, body);
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// JSON body for a v2 spot market sell order (`size` = base coin quantity).
pub fn market_sell_body(symbol: &str, size: &str, client_oid: &str) -> String {
    json!({
        "symbol": symbol,
        "side": "sell",
        "orderType": "market",
        "force": "gtc",
        "size": size,
        "clientOid": client_oid
    })
    .to_string()
}

/// True if a `/api/v2/spot/public/symbols` response lists `token` as `online`.
/// Before listing, Bitget answers with an error code and `data: null`.
pub fn symbol_is_online(resp: &Value, token: &str) -> bool {
    resp["data"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .any(|i| i["symbol"].as_str() == Some(token) && i["status"].as_str() == Some("online"))
        })
        .unwrap_or(false)
}

/// True if a Bitget REST response carries the success business code `00000`.
pub fn is_success_code(resp: &Value) -> bool {
    resp["code"].as_str() == Some("00000")
}

/// If a WebSocket text frame is a ticker update for `token`, return the instId.
pub fn ws_ticker_update_for(raw: &str, token: &str) -> Option<String> {
    let msg: Value = serde_json::from_str(raw).ok()?;
    let action = msg.get("action").and_then(Value::as_str)?;
    if action != "update" && action != "snapshot" {
        return None;
    }
    let inst = msg.get("arg")?.get("instId")?.as_str()?;
    (inst == token).then(|| inst.to_string())
}

/// Find the `available` balance of `coin` in an `/account/assets` response.
pub fn available_balance(resp: &Value, coin: &str) -> Option<f64> {
    resp["data"].as_array()?.iter().find_map(|a| {
        if a["coin"].as_str()? == coin {
            match &a["available"] {
                Value::String(s) => s.parse().ok(),
                Value::Number(n) => n.as_f64(),
                _ => None,
            }
        } else {
            None
        }
    })
}

/// Show only the first 6 characters of a secret.
pub fn redact(s: &str) -> String {
    if s.is_empty() {
        "<unset>".into()
    } else {
        format!("{}...", s.chars().take(6).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> Result<Config, Vec<String>> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn dry_run_is_default_and_needs_no_credentials() {
        let c = cfg(&[("TARGET_TOKEN", "pawsusdt"), ("COIN_AMOUNT", "100")]).unwrap();
        assert!(c.dry_run);
        assert_eq!(c.target_token, "PAWSUSDT");
        assert_eq!(c.base_coin, "PAWS");
        assert_eq!(c.formatted_symbol(), "PAWSUSDT");
        assert_eq!(c.poll_interval_ms, DEFAULT_POLL_INTERVAL_MS);
        assert!(!c.has_credentials());
    }

    #[test]
    fn live_mode_requires_real_credentials() {
        let errs = cfg(&[
            ("TARGET_TOKEN", "PAWSUSDT"),
            ("COIN_AMOUNT", "100"),
            ("DRY_RUN", "false"),
            ("BITGET_API_KEY", "your_api_key_here"),
        ])
        .unwrap_err();
        assert_eq!(errs.len(), 3, "{:?}", errs);
        assert!(errs.iter().any(|e| e.contains("placeholder")));

        let ok = cfg(&[
            ("TARGET_TOKEN", "PAWSUSDT"),
            ("COIN_AMOUNT", "100"),
            ("DRY_RUN", "0"),
            ("BITGET_API_KEY", "k"),
            ("BITGET_SECRET_KEY", "s"),
            ("BITGET_PASSPHRASE", "p"),
        ])
        .unwrap();
        assert!(!ok.dry_run && ok.has_credentials());
    }

    #[test]
    fn reports_all_errors_together() {
        let errs = cfg(&[("DRY_RUN", "maybe"), ("COIN_AMOUNT", "-5"), ("POLL_INTERVAL_MS", "1")]).unwrap_err();
        assert_eq!(errs.len(), 4, "{:?}", errs);
    }

    #[test]
    fn base_coin_override_and_derivation() {
        assert_eq!(derive_base_coin("BTCUSDC").as_deref(), Some("BTC"));
        assert_eq!(derive_base_coin("ETHBTC").as_deref(), Some("ETH"));
        assert_eq!(derive_base_coin("USDT"), None);
        assert!(cfg(&[("TARGET_TOKEN", "FOOBAR"), ("COIN_AMOUNT", "1")]).is_err());
        let c = cfg(&[("TARGET_TOKEN", "FOOBAR"), ("COIN_AMOUNT", "1"), ("BASE_COIN", "foo")]).unwrap();
        assert_eq!(c.base_coin, "FOO");
    }

    #[test]
    fn amount_validation() {
        assert_eq!(validate_amount("1020200").unwrap(), 1020200.0);
        assert!(validate_amount("0.5").is_ok());
        for bad in ["", "0", "0.0", "-1", "1e5", "1.2.3", ".", "abc", " 1"] {
            assert!(validate_amount(bad).is_err(), "{} should be rejected", bad);
        }
    }

    #[test]
    fn bool_parsing() {
        assert_eq!(parse_bool("TRUE"), Some(true));
        assert_eq!(parse_bool("off"), Some(false));
        assert_eq!(parse_bool("x"), None);
    }

    #[test]
    fn signature_matches_known_vector() {
        // Independently computed with:
        //   printf '1700000000000GET/api/v2/spot/account/assets?coin=PAWS' |
        //   openssl dgst -sha256 -hmac secret -binary | base64
        let sig = sign_request("secret", "1700000000000", "GET", "/api/v2/spot/account/assets?coin=PAWS", "");
        assert_eq!(sig, include_str!("../tests/fixtures/signature.txt").trim());
    }

    #[test]
    fn order_body_shape() {
        let v: Value = serde_json::from_str(&market_sell_body("PAWSUSDT", "10", "hft-1")).unwrap();
        assert_eq!(v["symbol"], "PAWSUSDT");
        assert_eq!(v["side"], "sell");
        assert_eq!(v["orderType"], "market");
        assert_eq!(v["size"], "10");
        assert_eq!(v["clientOid"], "hft-1");
    }

    #[test]
    fn symbol_detection() {
        let resp = json!({"code": "00000", "data": [
            {"symbol": "PAWSUSDT", "status": "gray"},
            {"symbol": "BTCUSDT", "status": "online"}
        ]});
        assert!(!symbol_is_online(&resp, "PAWSUSDT"));
        assert!(symbol_is_online(&resp, "BTCUSDT"));
        // Real response for a symbol that is not listed yet.
        let missing = json!({"code": "40034", "msg": "Parameter NOPEUSDT does not exist", "data": null});
        assert!(!symbol_is_online(&missing, "NOPEUSDT"));
        assert!(!is_success_code(&missing));
        assert!(is_success_code(&resp));
    }

    #[test]
    fn ws_detection() {
        let upd = r#"{"action":"snapshot","arg":{"instType":"SPOT","channel":"ticker","instId":"PAWSUSDT"},"data":[]}"#;
        assert_eq!(ws_ticker_update_for(upd, "PAWSUSDT").as_deref(), Some("PAWSUSDT"));
        assert_eq!(ws_ticker_update_for(upd, "BTCUSDT"), None);
        assert_eq!(ws_ticker_update_for(r#"{"event":"subscribe"}"#, "PAWSUSDT"), None);
        assert_eq!(ws_ticker_update_for("pong", "PAWSUSDT"), None);
    }

    #[test]
    fn balance_lookup_uses_base_coin() {
        let resp = json!({"data": [
            {"coin": "USDT", "available": "12.5"},
            {"coin": "PAWS", "available": "1500000"}
        ]});
        assert_eq!(available_balance(&resp, "PAWS"), Some(1_500_000.0));
        assert_eq!(available_balance(&resp, "PAWSUSDT"), None);
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let c = cfg(&[
            ("TARGET_TOKEN", "PAWSUSDT"),
            ("COIN_AMOUNT", "1"),
            ("BITGET_API_KEY", "bg_abcdefghijkl"),
            ("BITGET_SECRET_KEY", "supersecretvalue"),
            ("BITGET_PASSPHRASE", "hunter2"),
        ])
        .unwrap();
        let d = format!("{:?}", c);
        assert!(!d.contains("supersecretvalue") && !d.contains("hunter2") && !d.contains("ghijkl"));
        assert!(d.contains("bg_abc..."));
    }
}
