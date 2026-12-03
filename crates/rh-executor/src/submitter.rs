use crate::nonce_pool::EoaLease;
use crate::policy::GasBid;
use alloy::eips::eip2718::Encodable2718;
use alloy::network::{Ethereum, NetworkTransactionBuilder, TransactionBuilder};
use alloy::primitives::{Address, B256, Bytes};
use alloy::rpc::types::TransactionRequest;
use anyhow::{Context, bail};
use reqwest::Client;
use rh_common::GuardedSlot;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub enum SubmitOutcome {
    Accepted { tx_hash: B256, rtt_ms: f64 },
    ConditionFailedZeroGas { rtt_ms: f64 },
    CircuitBroken { reason: String },
}

/// Low-latency HTTPS/2 ALPN Sequencer submitter for Robinhood Chain (`4663`).
/// NOTE: Deliberately does NOT set `.http2_prior_knowledge()` (which breaks TLS/HTTPS).
pub struct SequencerSubmitter {
    http: Client,
    endpoint: String,
    chain_id: u64,
    consecutive_errors: AtomicU32,
    max_consecutive_errors: u32,
}

impl SequencerSubmitter {
    pub fn new(endpoint: String, chain_id: u64, max_consecutive_errors: u32) -> anyhow::Result<Self> {
        let http = Client::builder()
            .use_rustls_tls()
            .tcp_nodelay(true)
            .http2_keep_alive_interval(Some(Duration::from_secs(15)))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(16)
            .timeout(Duration::from_millis(800))
            .build()
            .context("failed to initialize rustls HTTP/2 sequencer client")?;

        Ok(Self {
            http,
            endpoint,
            chain_id,
            consecutive_errors: AtomicU32::new(0),
            max_consecutive_errors,
        })
    }

    pub fn is_tripped(&self) -> bool {
        self.consecutive_errors.load(Ordering::Acquire) >= self.max_consecutive_errors
    }

    pub fn record_onchain_revert(&self) {
        self.consecutive_errors.fetch_add(1, Ordering::AcqRel);
    }

    pub fn record_onchain_success(&self) {
        self.consecutive_errors.store(0, Ordering::Release);
    }

    /// Submit signed EIP-1559 tx via Arbitrum Nitro `eth_sendRawTransactionConditional`.
    /// Strictly uses `timestampMax` (L2 Unix seconds) + `knownAccounts` storage slots
    /// and NEVER passes L2 block numbers into `blockNumberMax` (which checks Ethereum L1 block).
    pub async fn submit_conditional(
        &self,
        lease: &mut EoaLease,
        executor: Address,
        calldata: Bytes,
        gas_limit: u64,
        bid: GasBid,
        guarded_slots: &[GuardedSlot],
        max_valid_secs: u64,
    ) -> anyhow::Result<SubmitOutcome> {
        if self.is_tripped() {
            return Ok(SubmitOutcome::CircuitBroken {
                reason: format!(
                    "consecutive error/revert limit reached ({})",
                    self.max_consecutive_errors
                ),
            });
        }

        let tx = TransactionRequest::default()
            .with_chain_id(self.chain_id)
            .with_nonce(lease.nonce)
            .with_to(executor)
            .with_input(calldata)
            .with_gas_limit(gas_limit)
            .with_max_priority_fee_per_gas(bid.max_priority_fee_per_gas)
            .with_max_fee_per_gas(bid.max_fee_per_gas);

        let envelope = NetworkTransactionBuilder::<Ethereum>::build(tx, lease.wallet()).await?;
        let raw_hex = format!("0x{}", hex::encode(envelope.encoded_2718()));

        let mut known_accounts = serde_json::Map::new();
        for g in guarded_slots {
            let entry = known_accounts
                .entry(format!("{:#x}", g.account))
                .or_insert_with(|| json!({}));
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(
                    format!("{:#x}", g.slot),
                    json!(format!("{:#x}", g.expected_value)),
                );
            }
        }

        let now_secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let ts_max_hex = format!("0x{:x}", now_secs.saturating_add(max_valid_secs.max(1)));

        let mut opts = serde_json::Map::new();
        opts.insert("timestampMax".to_string(), json!(ts_max_hex));
        if !known_accounts.is_empty() {
            opts.insert("knownAccounts".to_string(), Value::Object(known_accounts));
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_sendRawTransactionConditional",
            "params": [raw_hex, Value::Object(opts)]
        });

        let t0 = std::time::Instant::now();
        let resp: Value = self
            .http
            .post(&self.endpoint)
            .json(&payload)
            .send()
            .await?
            .json()
            .await?;
        let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;

        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
            if code == -32003 {
                // Precondition failed pre-inclusion -> ZERO gas spent!
                info!(rtt_ms, eoa = %lease.address, "Conditional tx rejected (-32003), zero gas lost");
                return Ok(SubmitOutcome::ConditionFailedZeroGas { rtt_ms });
            }
            self.consecutive_errors.fetch_add(1, Ordering::AcqRel);
            warn!(code, err = %err, rtt_ms, "Sequencer conditional submit error");
            bail!("Sequencer RPC error {code}: {err}");
        }

        let hash_str = resp["result"]
            .as_str()
            .context("missing result tx hash in sequencer response")?;
        let tx_hash: B256 = hash_str.parse()?;
        lease.commit_nonce();
        self.consecutive_errors.store(0, Ordering::Release);
        info!(%tx_hash, rtt_ms, eoa = %lease.address, nonce = lease.nonce, "Conditional tx ACCEPTED by sequencer");
        Ok(SubmitOutcome::Accepted { tx_hash, rtt_ms })
    }
}
