use alloy::primitives::{Address, B256, U256};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BotConfig {
    pub network: NetworkConfig,
    pub contracts: ContractsConfig,
    pub risk: RiskConfig,
    #[serde(default)]
    pub morpho_markets: Vec<MorphoMarketConfig>,
    #[serde(default)]
    pub seed_borrowers: Vec<SeedBorrowerConfig>,
    #[serde(default)]
    pub v4_pools: Vec<V4PoolConfig>,
    #[serde(default)]
    pub v3_exit_pools: Vec<V3ExitPoolConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NetworkConfig {
    pub chain_id: u64,
    pub rpc_url: String,
    pub sequencer_url: String,
    pub feed_url: String,
    pub delayed_feed_url: String,
    pub assets_api_url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ContractsConfig {
    pub morpho: Address,
    pub steakhouse_vault: Address,
    pub uni_v4_pool_manager: Address,
    pub uni_v4_position_manager: Address,
    pub uni_v4_state_view: Address,
    pub uni_v3_factory: Address,
    pub usdg: Address,
    pub weth: Address,
    pub executor: Address,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RiskConfig {
    pub shadow_mode: bool,
    pub eth_price_usd: f64,
    pub min_arb_profit_usd: f64,
    pub min_liq_profit_usd: f64,
    pub max_gas_share_of_gross_profit: f64,
    pub max_base_fee_gwei: f64,
    pub conditional_valid_secs: u64,
    pub max_l2_block_delay: u64,
    pub max_consecutive_reverts: u32,
    pub morpho_poll_interval_secs: u64,
    pub v4_scan_interval_ms: u64,
    pub whitelist_refresh_secs: u64,
    pub one_way_sequencer_offset_ms: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MorphoMarketConfig {
    pub id: B256,
    pub label: String,
    pub loan_token: Address,
    pub collateral_token: Address,
    pub oracle: Address,
    pub irm: Address,
    pub lltv: String,
    pub loan_decimals: u8,
    pub collateral_decimals: u8,
}

impl MorphoMarketConfig {
    pub fn lltv_u256(&self) -> anyhow::Result<U256> {
        U256::from_str_radix(&self.lltv, 10).context("invalid lltv decimal string")
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SeedBorrowerConfig {
    pub market_id: B256,
    pub borrower: Address,
    pub label: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct V4PoolConfig {
    pub label: String,
    pub pool_id: B256,
    pub currency0: Address,
    pub currency1: Address,
    pub symbol0: String,
    pub symbol1: String,
    pub decimals0: u8,
    pub decimals1: u8,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct V3ExitPoolConfig {
    pub dex: String,
    pub name: String,
    pub address: Address,
    #[serde(default)]
    pub token0: Option<Address>,
    #[serde(default)]
    pub token1: Option<Address>,
}

impl BotConfig {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("failed to read config {}", path.as_ref().display()))?;
        let cfg: Self = toml::from_str(&raw).context("failed to parse TOML config")?;
        Ok(cfg)
    }
}
