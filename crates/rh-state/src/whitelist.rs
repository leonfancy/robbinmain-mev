use alloy::primitives::Address;
use dashmap::DashMap;
use reqwest::Client;
use rh_common::{CHAIN_ID, StockTokenInfo};
use serde_json::Value;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Official Robinhood Chain ERC-8056 stock token whitelist synced from `/rhj/assets`.
/// Strictly binds EIP-55 addresses so counterfeit tokens (e.g. 350+ fake GME/NVDA pools) are never traded.
#[derive(Clone)]
pub struct StockWhitelist {
    http: Client,
    api_url: String,
    by_address: Arc<DashMap<Address, StockTokenInfo>>,
}

impl StockWhitelist {
    pub fn new(api_url: String) -> anyhow::Result<Self> {
        let http = Client::builder()
            .use_rustls_tls()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            http,
            api_url,
            by_address: Arc::new(DashMap::new()),
        })
    }

    /// Sync all Chain 4663 stock tokens and return `(total_count, pending_corporate_actions)`.
    pub async fn refresh(&self) -> anyhow::Result<(usize, Vec<StockTokenInfo>)> {
        let resp: Value = self
            .http
            .get(&self.api_url)
            .header("User-Agent", "rh-mev/1.0")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let arr = if let Some(a) = resp.as_array() {
            a.as_slice()
        } else if let Some(a) = resp.get("assets").and_then(|v| v.as_array()) {
            a.as_slice()
        } else if let Some(a) = resp.get("results").and_then(|v| v.as_array()) {
            a.as_slice()
        } else {
            &[]
        };

        let mut count = 0usize;
        let mut pending_actions = Vec::new();

        for item in arr {
            let Some(deps) = item.get("deployments").and_then(|v| v.as_array()) else {
                continue;
            };
            for dep in deps {
                let cid = dep.get("chainId").and_then(|v| v.as_u64()).unwrap_or(0);
                if cid != CHAIN_ID {
                    continue;
                }
                let Some(addr_s) = dep.get("contractAddress").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Ok(address) = Address::from_str(addr_s) else {
                    continue;
                };
                let symbol = item
                    .get("tokenSymbol")
                    .or_else(|| item.get("symbol"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("UNKNOWN")
                    .to_string();
                let cur_mult = parse_mult(item.get("currentMultiplier")).unwrap_or(1.0);
                let pend_mult = parse_mult(item.get("pendingMultiplier"));
                let pend_time = item
                    .get("pendingMultiplierEffectiveTime")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                let info = StockTokenInfo {
                    symbol,
                    address,
                    current_multiplier: cur_mult,
                    pending_multiplier: pend_mult,
                    pending_effective_time: pend_time,
                };
                if info.pending_multiplier.is_some() {
                    warn!(
                        symbol = %info.symbol,
                        cur = info.current_multiplier,
                        pending = ?info.pending_multiplier,
                        effective_at = ?info.pending_effective_time,
                        "ERC-8056 corporate action multiplier update scheduled!"
                    );
                    pending_actions.push(info.clone());
                }
                self.by_address.insert(address, info);
                count += 1;
            }
        }

        info!(
            count,
            pending = pending_actions.len(),
            "Refreshed official /rhj/assets ERC-8056 whitelist"
        );
        Ok((count, pending_actions))
    }

    pub fn is_official_stock(&self, addr: &Address) -> bool {
        self.by_address.contains_key(addr)
    }

    pub fn get(&self, addr: &Address) -> Option<StockTokenInfo> {
        self.by_address.get(addr).map(|r| r.clone())
    }

    pub fn len(&self) -> usize {
        self.by_address.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_address.is_empty()
    }
}

fn parse_mult(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if !s.is_empty() => s.parse::<f64>().ok(),
        _ => None,
    }
}
