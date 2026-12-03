use alloy::primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StockTokenInfo {
    pub symbol: String,
    pub address: Address,
    pub current_multiplier: f64,
    pub pending_multiplier: Option<f64>,
    pub pending_effective_time: Option<String>,
}

/// Conditional storage precondition for `eth_sendRawTransactionConditional`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GuardedSlot {
    pub account: Address,
    pub slot: B256,
    pub expected_value: B256,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Opportunity {
    MorphoLiquidation {
        market_id: B256,
        market_label: String,
        borrower: Address,
        health_factor: f64,
        seized_assets: U256,
        est_gross_profit_usd: f64,
        est_gas_units: u64,
        est_net_profit_usd: f64,
        calldata: Bytes,
        guarded_slots: Vec<GuardedSlot>,
        predicted_liq_ts: Option<u64>,
        trigger_source: String,
        detected_at_ms: u64,
    },
    V4TriangularArb {
        path_label: String,
        hops: usize,
        amount_in: U256,
        profit_token: Address,
        est_gross_profit_usd: f64,
        est_gas_units: u64,
        est_net_profit_usd: f64,
        calldata: Bytes,
        guarded_slots: Vec<GuardedSlot>,
        has_hooks: bool,
        trigger_source: String,
        detected_at_ms: u64,
    },
}

impl Opportunity {
    pub fn est_gross_profit_usd(&self) -> f64 {
        match self {
            Self::MorphoLiquidation { est_gross_profit_usd, .. }
            | Self::V4TriangularArb { est_gross_profit_usd, .. } => *est_gross_profit_usd,
        }
    }

    pub fn est_net_profit_usd(&self) -> f64 {
        match self {
            Self::MorphoLiquidation { est_net_profit_usd, .. }
            | Self::V4TriangularArb { est_net_profit_usd, .. } => *est_net_profit_usd,
        }
    }

    pub fn est_gas_units(&self) -> u64 {
        match self {
            Self::MorphoLiquidation { est_gas_units, .. }
            | Self::V4TriangularArb { est_gas_units, .. } => *est_gas_units,
        }
    }

    pub fn calldata(&self) -> &Bytes {
        match self {
            Self::MorphoLiquidation { calldata, .. } | Self::V4TriangularArb { calldata, .. } => {
                calldata
            }
        }
    }

    pub fn guarded_slots(&self) -> &[GuardedSlot] {
        match self {
            Self::MorphoLiquidation { guarded_slots, .. }
            | Self::V4TriangularArb { guarded_slots, .. } => guarded_slots,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::MorphoLiquidation { market_label, borrower, .. } => {
                format!("MorphoLiq({market_label} @ {borrower:#x})")
            }
            Self::V4TriangularArb { path_label, .. } => format!("V4Arb({path_label})"),
        }
    }

    pub fn detected_at_ms(&self) -> u64 {
        match self {
            Self::MorphoLiquidation { detected_at_ms, .. }
            | Self::V4TriangularArb { detected_at_ms, .. } => *detected_at_ms,
        }
    }
}
