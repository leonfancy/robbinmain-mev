use alloy::primitives::{Address, B256, Bytes, U256, keccak256};
use anyhow::{Context, bail};
use dashmap::DashMap;
use reqwest::Client;
use revm::bytecode::Bytecode;
use revm::database_interface::DatabaseRef;
use revm::state::AccountInfo;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Lightweight, rate-limit-conscious JSON-RPC client supporting HTTP/2 Keep-Alive & JSON-RPC batching.
/// Works identically against a remote RPC (Stage 1) or local pruned Nitro node on `127.0.0.1:8547` (Stage 2).
#[derive(Clone)]
pub struct RpcClient {
    http: Client,
    url: String,
}

impl RpcClient {
    pub fn new(url: String) -> anyhow::Result<Self> {
        let http = Client::builder()
            .use_rustls_tls()
            .user_agent("rh-mev/1.0")
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(16)
            .timeout(Duration::from_secs(12))
            .build()
            .context("failed to build RPC HTTP client")?;
        Ok(Self { http, url })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    async fn post_json_with_retry(&self, body: &Value) -> anyhow::Result<Value> {
        let mut delay_ms = 250u64;
        for attempt in 0..3 {
            let resp = self.http.post(&self.url).json(body).send().await?;
            if resp.status().as_u16() == 429 && attempt < 2 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms *= 3;
                continue;
            }
            let val: Value = resp.error_for_status()?.json().await?;
            return Ok(val);
        }
        bail!("RPC rate limited (429) after retries")
    }

    pub async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params
        });
        let resp: Value = self.post_json_with_retry(&body).await?;
        if let Some(err) = resp.get("error") {
            bail!("RPC {method} error: {err}");
        }
        Ok(resp["result"].clone())
    }

    /// Execute a batch of JSON-RPC requests in a single HTTP round-trip to avoid rate limits.
    pub async fn batch(&self, calls: &[(String, Value)]) -> anyhow::Result<Vec<Option<Value>>> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = vec![None; calls.len()];
        for (chunk_idx, chunk) in calls.chunks(25).enumerate() {
            if chunk_idx > 0 {
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            let base = chunk_idx * 25;
            let payload: Value = Value::Array(
                chunk
                    .iter()
                    .enumerate()
                    .map(|(i, (m, p))| {
                        json!({
                            "jsonrpc": "2.0",
                            "id": base + i,
                            "method": m,
                            "params": p
                        })
                    })
                    .collect(),
            );

            let resp_val: Value = self.post_json_with_retry(&payload).await?;

            if let Some(arr) = resp_val.as_array() {
                for item in arr {
                    if let Some(id) = item.get("id").and_then(|v| v.as_u64()) {
                        let idx = id as usize;
                        if idx < results.len() && item.get("error").is_none() {
                            results[idx] = Some(item["result"].clone());
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    pub async fn eth_call(&self, to: Address, data: &[u8]) -> anyhow::Result<Bytes> {
        let res = self
            .call(
                "eth_call",
                json!([{"to": format!("{to:#x}"), "data": format!("0x{}", hex::encode(data))}, "latest"]),
            )
            .await?;
        let s = res.as_str().unwrap_or("0x");
        let raw = hex::decode(s.trim_start_matches("0x"))?;
        Ok(Bytes::from(raw))
    }

    /// Zero-cache live RPC `eth_call` with optional `stateOverrides` (code + stateDiff).
    /// Returns `Ok(Ok(return_bytes))` on success, `Ok(Err(revert_msg))` on EVM revert.
    pub async fn eth_call_with_override(
        &self,
        from: Address,
        to: Address,
        data: &[u8],
        code_override: Option<&Bytes>,
        state_diff: &[(B256, B256)],
    ) -> anyhow::Result<Result<Bytes, String>> {
        let mut override_obj = serde_json::Map::new();
        if let Some(code) = code_override {
            override_obj.insert("code".to_string(), json!(format!("0x{}", hex::encode(code))));
        }
        if !state_diff.is_empty() {
            let mut diff_map = serde_json::Map::new();
            for (slot, val) in state_diff {
                diff_map.insert(format!("{slot:#x}"), json!(format!("{val:#x}")));
            }
            override_obj.insert("stateDiff".to_string(), Value::Object(diff_map));
        }

        let tx_obj = json!({
            "from": format!("{from:#x}"),
            "to": format!("{to:#x}"),
            "data": format!("0x{}", hex::encode(data)),
            "gas": "0x2625a0"
        });
        let params = if override_obj.is_empty() {
            json!([tx_obj, "latest"])
        } else {
            let mut overrides = serde_json::Map::new();
            overrides.insert(format!("{to:#x}"), Value::Object(override_obj));
            json!([tx_obj, "latest", Value::Object(overrides)])
        };

        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_call",
            "params": params
        });
        let resp = self.post_json_with_retry(&body).await?;
        if let Some(err) = resp.get("error") {
            return Ok(Err(err.to_string()));
        }
        let s = resp["result"].as_str().unwrap_or("0x");
        let raw = hex::decode(s.trim_start_matches("0x"))?;
        Ok(Ok(Bytes::from(raw)))
    }

    pub async fn eth_get_storage_at(&self, addr: Address, slot: B256) -> anyhow::Result<B256> {
        let res = self
            .call(
                "eth_getStorageAt",
                json!([format!("{addr:#x}"), format!("{slot:#x}"), "latest"]),
            )
            .await?;
        let s = res.as_str().unwrap_or("0x0");
        let u = parse_u256_hex(s)?;
        Ok(B256::from(u.to_be_bytes::<32>()))
    }

    pub async fn eth_get_code(&self, addr: Address) -> anyhow::Result<Bytes> {
        let res = self
            .call("eth_getCode", json!([format!("{addr:#x}"), "latest"]))
            .await?;
        let s = res.as_str().unwrap_or("0x");
        let raw = hex::decode(s.trim_start_matches("0x"))?;
        Ok(Bytes::from(raw))
    }

    pub async fn eth_get_balance(&self, addr: Address) -> anyhow::Result<U256> {
        let res = self
            .call("eth_getBalance", json!([format!("{addr:#x}"), "latest"]))
            .await?;
        parse_u256_hex(res.as_str().unwrap_or("0x0"))
    }

    pub async fn eth_get_nonce(&self, addr: Address) -> anyhow::Result<u64> {
        let res = self
            .call(
                "eth_getTransactionCount",
                json!([format!("{addr:#x}"), "latest"]),
            )
            .await?;
        parse_u64_hex(res.as_str().unwrap_or("0x0"))
    }

    pub async fn eth_block_number(&self) -> anyhow::Result<u64> {
        let res = self.call("eth_blockNumber", json!([])).await?;
        parse_u64_hex(res.as_str().unwrap_or("0x0"))
    }

    pub async fn eth_gas_price(&self) -> anyhow::Result<u128> {
        let res = self.call("eth_gasPrice", json!([])).await?;
        Ok(parse_u256_hex(res.as_str().unwrap_or("0x0"))?.to::<u128>())
    }

    pub async fn eth_max_priority_fee(&self) -> anyhow::Result<u128> {
        let res = self.call("eth_maxPriorityFeePerGas", json!([])).await?;
        Ok(parse_u256_hex(res.as_str().unwrap_or("0x0"))?.to::<u128>())
    }
}

pub fn parse_u64_hex(s: &str) -> anyhow::Result<u64> {
    let clean = s.trim_start_matches("0x");
    if clean.is_empty() {
        return Ok(0);
    }
    Ok(u64::from_str_radix(clean, 16)?)
}

pub fn parse_u256_hex(s: &str) -> anyhow::Result<U256> {
    let clean = s.trim_start_matches("0x");
    if clean.is_empty() {
        return Ok(U256::ZERO);
    }
    Ok(U256::from_str_radix(clean, 16)?)
}

/// Thread-safe in-memory `revm::DatabaseRef` backed by `DashMap` hot cache + lazy RPC/LocalNitro fallback.
/// Tracks exact cache hits vs misses so Shadow Mode quantifies whether a local node is needed.
#[derive(Clone)]
pub struct CachedRpcDb {
    rpc: RpcClient,
    accounts: Arc<DashMap<Address, AccountInfo>>,
    storage: Arc<DashMap<(Address, U256), U256>>,
    code_by_hash: Arc<DashMap<B256, Bytecode>>,
    pub cache_hits: Arc<AtomicU64>,
    pub cache_misses: Arc<AtomicU64>,
}

impl CachedRpcDb {
    pub fn new(rpc: RpcClient) -> Self {
        Self {
            rpc,
            accounts: Arc::new(DashMap::new()),
            storage: Arc::new(DashMap::new()),
            code_by_hash: Arc::new(DashMap::new()),
            cache_hits: Arc::new(AtomicU64::new(0)),
            cache_misses: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn rpc(&self) -> &RpcClient {
        &self.rpc
    }

    /// Inject custom contract bytecode/account state (e.g. local `RobinhoodArbExecutor` in Shadow Mode).
    pub fn insert_account(&self, addr: Address, balance: U256, nonce: u64, runtime_code: Bytes) {
        let code_hash = if runtime_code.is_empty() {
            revm::primitives::KECCAK_EMPTY
        } else {
            keccak256(&runtime_code)
        };
        let bytecode = Bytecode::new_raw(runtime_code);
        self.code_by_hash.insert(code_hash, bytecode.clone());
        self.accounts.insert(
            addr,
            AccountInfo {
                balance,
                nonce,
                code_hash,
                code: Some(bytecode),
                account_id: None,
            },
        );
    }

    /// Update a hot storage slot directly (e.g. after Feed refresh or RPC batch sync).
    pub fn insert_storage(&self, addr: Address, slot: U256, value: U256) {
        self.storage.insert((addr, slot), value);
    }

    /// Clear mutable storage cache on new block if full refresh is requested while keeping immutable bytecodes!
    pub fn clear_storage_cache(&self) {
        self.storage.clear();
    }

    /// Create an ephemeral per-scan view sharing immutable contract bytecodes (`accounts`/`code_by_hash`)
    /// but using a **fresh empty storage map** so dynamic V4 Hook fees and tickBitmaps never go stale!
    pub fn fresh_storage_view(&self, pinned_slots: &[(Address, U256, U256)]) -> Self {
        let fresh_storage = Arc::new(DashMap::new());
        for &(addr, slot, val) in pinned_slots {
            fresh_storage.insert((addr, slot), val);
        }
        Self {
            rpc: self.rpc.clone(),
            accounts: Arc::clone(&self.accounts),
            storage: fresh_storage,
            code_by_hash: Arc::clone(&self.code_by_hash),
            cache_hits: Arc::clone(&self.cache_hits),
            cache_misses: Arc::clone(&self.cache_misses),
        }
    }

    pub fn cache_hit_rate(&self) -> f64 {
        let h = self.cache_hits.load(Ordering::Relaxed);
        let m = self.cache_misses.load(Ordering::Relaxed);
        if h + m == 0 {
            1.0
        } else {
            h as f64 / (h + m) as f64
        }
    }
}

#[derive(Debug, Clone)]
pub struct DbErr(pub String);

impl std::fmt::Display for DbErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DbErr {}

impl revm::database_interface::DBErrorMarker for DbErr {}

impl DatabaseRef for CachedRpcDb {
    type Error = DbErr;

    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        if let Some(acc) = self.accounts.get(&address) {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(acc.clone()));
        }
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        let rpc = self.rpc.clone();
        let res: anyhow::Result<AccountInfo> = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let (bal, nonce, code) = tokio::try_join!(
                    rpc.eth_get_balance(address),
                    rpc.eth_get_nonce(address),
                    rpc.eth_get_code(address),
                )?;
                let code_hash = if code.is_empty() {
                    revm::primitives::KECCAK_EMPTY
                } else {
                    keccak256(&code)
                };
                let bc = Bytecode::new_raw(code);
                Ok(AccountInfo {
                    balance: bal,
                    nonce,
                    code_hash,
                    code: Some(bc),
                    account_id: None,
                })
            })
        });
        let info = res.map_err(|e| DbErr(e.to_string()))?;
        if let Some(code) = &info.code {
            self.code_by_hash.insert(info.code_hash, code.clone());
        }
        self.accounts.insert(address, info.clone());
        Ok(Some(info))
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        if let Some(bc) = self.code_by_hash.get(&code_hash) {
            return Ok(bc.clone());
        }
        Ok(Bytecode::default())
    }

    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        if let Some(v) = self.storage.get(&(address, index)) {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(*v);
        }
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        let rpc = self.rpc.clone();
        let slot = B256::from(index.to_be_bytes::<32>());
        let val = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(async move { rpc.eth_get_storage_at(address, slot).await })
        })
        .map_err(|e| DbErr(e.to_string()))?;
        let u = U256::from_be_bytes(val.0);
        self.storage.insert((address, index), u);
        Ok(u)
    }

    fn block_hash_ref(&self, _number: u64) -> Result<B256, Self::Error> {
        Ok(B256::ZERO)
    }
}
