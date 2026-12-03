use rh_common::{FLOOR_BASE_FEE_WEI, RiskConfig};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderingMode {
    /// Current Robinhood Chain strict FCFS: tip = 0, cap = max(3x base_fee, 0.06 gwei)
    Fcfs,
    /// Arbitrum Elara PGA mode: dynamically bid a share of marginal EV as priority fee
    Pga,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FeeSnapshot {
    pub base_fee_wei: u128,
    pub recommended_tip_wei: u128,
    pub l1_base_fee_est_wei: u128,
    pub mode: OrderingMode,
    pub updated_at_ms: u64,
}

impl Default for FeeSnapshot {
    fn default() -> Self {
        Self {
            base_fee_wei: FLOOR_BASE_FEE_WEI,
            recommended_tip_wei: 0,
            l1_base_fee_est_wei: 0,
            mode: OrderingMode::Fcfs,
            updated_at_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GasBid {
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
    pub est_gas_cost_usd: f64,
}

/// Decoupled ordering & fee pricing engine supporting zero-downtime hot switch from FCFS to PGA.
pub struct OrderingPolicy {
    mode: AtomicU8, // 0 = Fcfs, 1 = Pga
    base_fee_wei: AtomicU64,
    recommended_tip_wei: AtomicU64,
    l1_base_fee_est_wei: AtomicU64,
    pga_consecutive_signals: AtomicU64,
    pga_profit_share_bps: u64,
}

impl OrderingPolicy {
    pub fn new(pga_profit_share_bps: u64) -> Self {
        Self {
            mode: AtomicU8::new(0),
            base_fee_wei: AtomicU64::new(FLOOR_BASE_FEE_WEI as u64),
            recommended_tip_wei: AtomicU64::new(0),
            l1_base_fee_est_wei: AtomicU64::new(0),
            pga_consecutive_signals: AtomicU64::new(0),
            pga_profit_share_bps: pga_profit_share_bps.clamp(1_000, 9_000),
        }
    }

    /// Feed latest on-chain fee readings; automatically hot-switches to PGA if
    /// `eth_maxPriorityFeePerGas > 0` persists for 3 consecutive checks.
    pub fn update_fees(
        &self,
        base_fee_wei: u128,
        recommended_tip_wei: u128,
        l1_base_fee_est_wei: u128,
    ) -> OrderingMode {
        self.base_fee_wei
            .store(base_fee_wei.min(u64::MAX as u128) as u64, Ordering::Release);
        self.recommended_tip_wei.store(
            recommended_tip_wei.min(u64::MAX as u128) as u64,
            Ordering::Release,
        );
        self.l1_base_fee_est_wei.store(
            l1_base_fee_est_wei.min(u64::MAX as u128) as u64,
            Ordering::Release,
        );

        if recommended_tip_wei > 0 {
            let count = self.pga_consecutive_signals.fetch_add(1, Ordering::AcqRel) + 1;
            if count >= 3 {
                self.mode.store(1, Ordering::Release);
            }
        } else {
            self.pga_consecutive_signals.store(0, Ordering::Release);
            self.mode.store(0, Ordering::Release);
        }
        self.current_mode()
    }

    pub fn current_mode(&self) -> OrderingMode {
        if self.mode.load(Ordering::Acquire) == 1 {
            OrderingMode::Pga
        } else {
            OrderingMode::Fcfs
        }
    }

    pub fn snapshot(&self, now_ms: u64) -> FeeSnapshot {
        FeeSnapshot {
            base_fee_wei: self.base_fee_wei.load(Ordering::Acquire) as u128,
            recommended_tip_wei: self.recommended_tip_wei.load(Ordering::Acquire) as u128,
            l1_base_fee_est_wei: self.l1_base_fee_est_wei.load(Ordering::Acquire) as u128,
            mode: self.current_mode(),
            updated_at_ms: now_ms,
        }
    }

    /// Compute optimal EIP-1559 fee bid and enforce dynamic Base Fee & EV circuit breakers.
    pub fn price_and_check_ev(
        &self,
        gas_units: u64,
        gross_profit_usd: f64,
        risk: &RiskConfig,
    ) -> Result<GasBid, String> {
        let base_fee = self.base_fee_wei.load(Ordering::Acquire) as u128;
        let base_fee_gwei = (base_fee as f64) / 1e9;
        if base_fee_gwei > risk.max_base_fee_gwei {
            return Err(format!(
                "base_fee circuit breaker: {base_fee_gwei:.4} gwei > max {:.4} gwei",
                risk.max_base_fee_gwei
            ));
        }

        // Arbitrum charges actual base_fee (plus tip only when PGA is enabled).
        let base_gas_eth = ((gas_units as f64) * (base_fee as f64)) / 1e18;
        let base_gas_usd = base_gas_eth * risk.eth_price_usd;

        if gross_profit_usd <= 0.0 {
            return Err("non-positive gross profit".to_string());
        }

        let mode = self.current_mode();
        let (max_priority, max_fee, est_cost_usd) = match mode {
            OrderingMode::Fcfs => {
                // Triport FCFS best practice: tip = 0, cap = max(3 * base_fee, 0.06 gwei)
                let cap = base_fee.saturating_mul(3).max(60_000_000);
                (0u128, cap, base_gas_usd)
            }
            OrderingMode::Pga => {
                let net_before_tip_usd = (gross_profit_usd - base_gas_usd).max(0.0);
                let bid_usd = net_before_tip_usd * (self.pga_profit_share_bps as f64 / 10_000.0);
                let bid_wei_total = ((bid_usd / risk.eth_price_usd) * 1e18) as u128;
                let tip_per_gas = bid_wei_total / (gas_units.max(1) as u128);
                let min_tip = self.recommended_tip_wei.load(Ordering::Acquire) as u128;
                let final_tip = tip_per_gas.max(min_tip);
                let cap = base_fee.saturating_mul(2).saturating_add(final_tip);
                let total_usd =
                    base_gas_usd + (((gas_units as f64) * (final_tip as f64)) / 1e18) * risk.eth_price_usd;
                (final_tip, cap, total_usd)
            }
        };

        if matches!(mode, OrderingMode::Fcfs)
            && est_cost_usd > risk.max_gas_share_of_gross_profit * gross_profit_usd
        {
            return Err(format!(
                "gas share breaker: gas ${est_cost_usd:.4} > {:.0}% of gross ${gross_profit_usd:.4}",
                risk.max_gas_share_of_gross_profit * 100.0
            ));
        }

        Ok(GasBid {
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: max_priority,
            est_gas_cost_usd: est_cost_usd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_risk() -> RiskConfig {
        RiskConfig {
            shadow_mode: true,
            eth_price_usd: 1700.0,
            min_arb_profit_usd: 0.5,
            min_liq_profit_usd: 10.0,
            max_gas_share_of_gross_profit: 0.30,
            max_base_fee_gwei: 2.0,
            conditional_valid_secs: 2,
            max_l2_block_delay: 15,
            max_consecutive_reverts: 5,
            morpho_poll_interval_secs: 15,
            v4_scan_interval_ms: 2000,
            whitelist_refresh_secs: 300,
            one_way_sequencer_offset_ms: 6,
        }
    }

    #[test]
    fn test_fcfs_and_pga_hot_switch() {
        let p = OrderingPolicy::new(6000);
        let risk = test_risk();
        assert_eq!(p.current_mode(), OrderingMode::Fcfs);

        let bid = p.price_and_check_ev(310_000, 1.50, &risk).unwrap();
        assert_eq!(bid.max_priority_fee_per_gas, 0);
        assert_eq!(bid.max_fee_per_gas, 60_000_000); // 3x 0.02 gwei = 0.06 gwei

        // Congestion cliff at 7.13 gwei trips circuit breaker
        p.update_fees(7_130_000_000, 0, 0);
        assert!(p.price_and_check_ev(310_000, 1.50, &risk).is_err());

        // 3 consecutive non-zero tip readings trigger PGA hot switch
        p.update_fees(20_000_000, 1_000_000, 0);
        p.update_fees(20_000_000, 1_000_000, 0);
        assert_eq!(p.current_mode(), OrderingMode::Fcfs);
        p.update_fees(20_000_000, 1_000_000, 0);
        assert_eq!(p.current_mode(), OrderingMode::Pga);
        let pga_bid = p.price_and_check_ev(300_000, 100.0, &risk).unwrap();
        assert!(pga_bid.max_priority_fee_per_gas > 0);
    }
}
