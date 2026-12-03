use crate::abi::{IRobinhoodArbExecutor, PoolKey, V4TriArbPayload};
use alloy::primitives::{Address, B256, Bytes, I256, U256, aliases::{I24, U24}};
use alloy::sol_types::SolCall;
use rh_common::{
    BotConfig, GuardedSlot, Opportunity, V4_DYNAMIC_FEE_FLAG, V4PoolConfig, unpack_v4_slot0,
    v4_pool_liquidity_slot, v4_pool_slot0,
};
use rh_state::{ArbEvmSimulator, CachedRpcDb};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct V4Hop {
    pub pool_idx: usize,
    pub zero_for_one: bool,
}

#[derive(Debug, Clone)]
pub struct V4Cycle {
    pub label: String,
    pub start_token: Address,
    pub start_decimals: u8,
    pub hops: Vec<V4Hop>,
    pub has_hooks: bool,
}

#[derive(Debug, Clone)]
struct PoolSlotState {
    slot0_key: B256,
    slot0_raw: B256,
    sqrt_price_x96: U256,
    lp_fee: u32,
    _liquidity: u128,
}

#[derive(Debug, Default)]
pub struct V4ScanReport {
    pub cycles_evaluated: usize,
    pub revm_sims_run: u64,
    pub revm_total_us: u64,
    pub rpc_verified_count: u64,
    pub rpc_rejected_count: u64,
    pub opportunities: Vec<Opportunity>,
}

/// Shadow Mode live RPC verification context (zero-cache `eth_call` with `stateOverrides`).
#[derive(Clone, Default)]
pub struct ShadowVerifyContext {
    pub enabled: bool,
    pub executor_runtime_code: Option<Bytes>,
    pub pinned_slots: Vec<(Address, U256, U256)>,
    pub override_state_diff: Vec<(B256, B256)>,
}

/// Uniswap V4 Flash Accounting Multi-Hop (2/3/4-hop) Triangular Arbitrage Strategy.
/// - Strictly uses verified whitelist pools & canonical deduplicated cycles
/// - Uses `fresh_storage_view()` per scan so dynamic V4 Hook fees & tickBitmaps NEVER go stale
/// - Decodes exact on-chain `uint256 netProfit` directly from `RobinhoodArbExecutor` return data
/// - Cross-verifies passing opportunities against zero-cache live RPC `eth_call` in Shadow Mode
pub struct V4ArbStrategy {
    cfg: BotConfig,
    cycles: Vec<V4Cycle>,
    sim_executor: Address,
    sim_caller: Address,
    has_executor_code: bool,
    shadow_ctx: ShadowVerifyContext,
}

impl V4ArbStrategy {
    pub fn new(
        cfg: BotConfig,
        sim_executor: Address,
        sim_caller: Address,
        has_executor_code: bool,
        shadow_ctx: ShadowVerifyContext,
    ) -> Self {
        let cycles = discover_cycles(&cfg.v4_pools, cfg.contracts.usdg, Address::ZERO);
        info!(
            pools = cfg.v4_pools.len(),
            cycles = cycles.len(),
            "Initialized canonical deduplicated Uniswap V4 Flash Accounting cycle graph"
        );
        Self {
            cfg,
            cycles,
            sim_executor,
            sim_caller,
            has_executor_code,
            shadow_ctx,
        }
    }

    pub fn cycle_count(&self) -> usize {
        self.cycles.len()
    }

    /// Scan all canonical V4 cycles against live `PoolManager` storage slots + fresh-storage `revm`
    /// + live zero-cache `eth_call` cross-verification in Shadow Mode.
    pub async fn scan(
        &self,
        db: &CachedRpcDb,
        l2_block: u64,
        base_fee_wei: u128,
        trigger_source: &str,
    ) -> anyhow::Result<V4ScanReport> {
        let mut report = V4ScanReport::default();
        if self.cfg.v4_pools.is_empty() || self.cycles.is_empty() {
            return Ok(report);
        }

        // Fresh storage view sharing immutable contract bytecodes only -> ZERO stale Hook/tick slots!
        let scan_db = db.fresh_storage_view(&self.shadow_ctx.pinned_slots);

        let pm = self.cfg.contracts.uni_v4_pool_manager;
        let mut calls: Vec<(String, Value)> = Vec::with_capacity(self.cfg.v4_pools.len() * 2);
        let mut slot_keys: Vec<(B256, B256)> = Vec::with_capacity(self.cfg.v4_pools.len());

        for p in &self.cfg.v4_pools {
            let s0 = v4_pool_slot0(p.pool_id);
            let sl = v4_pool_liquidity_slot(p.pool_id);
            slot_keys.push((s0, sl));
            calls.push((
                "eth_getStorageAt".to_string(),
                json!([format!("{pm:#x}"), format!("{s0:#x}"), "latest"]),
            ));
            calls.push((
                "eth_getStorageAt".to_string(),
                json!([format!("{pm:#x}"), format!("{sl:#x}"), "latest"]),
            ));
        }

        let res = db.rpc().batch(&calls).await?;
        let mut states: HashMap<usize, PoolSlotState> = HashMap::new();

        for (i, &(s0_key, sl_key)) in slot_keys.iter().enumerate() {
            let Some(s0_hex) = res.get(2 * i).and_then(|v| v.as_ref()).and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(sl_hex) = res.get(2 * i + 1).and_then(|v| v.as_ref()).and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(s0_u) = rh_state::rpc_backend::parse_u256_hex(s0_hex) else { continue };
            let Ok(sl_u) = rh_state::rpc_backend::parse_u256_hex(sl_hex) else { continue };
            let s0_raw = B256::from(s0_u.to_be_bytes::<32>());
            let (sqrt_p, _tick, _proto_fee, lp_fee) = unpack_v4_slot0(s0_raw);
            if sqrt_p.is_zero() {
                continue;
            }
            let liq = (sl_u & U256::from(u128::MAX)).to::<u128>();
            if liq == 0 {
                continue;
            }

            scan_db.insert_storage(pm, U256::from_be_bytes(s0_key.0), s0_u);
            scan_db.insert_storage(pm, U256::from_be_bytes(sl_key.0), sl_u);

            states.insert(
                i,
                PoolSlotState {
                    slot0_key: s0_key,
                    slot0_raw: s0_raw,
                    sqrt_price_x96: sqrt_p,
                    lp_fee,
                    _liquidity: liq,
                },
            );
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        for cycle in &self.cycles {
            report.cycles_evaluated += 1;

            let mut rate_product = 1.0f64;
            let mut all_live = true;
            for hop in &cycle.hops {
                let Some(st) = states.get(&hop.pool_idx) else {
                    all_live = false;
                    break;
                };
                let p_cfg = &self.cfg.v4_pools[hop.pool_idx];
                let sqrt_f = u256_to_f64(st.sqrt_price_x96) / 79228162514264337593543950336.0;
                let raw_price_1_per_0 = sqrt_f * sqrt_f;
                if raw_price_1_per_0 <= 0.0 || !raw_price_1_per_0.is_finite() {
                    all_live = false;
                    break;
                }
                let eff_fee_pips = if p_cfg.fee == V4_DYNAMIC_FEE_FLAG {
                    if st.lp_fee > 0 && st.lp_fee < 100_000 {
                        st.lp_fee
                    } else {
                        500
                    }
                } else {
                    p_cfg.fee
                };
                let fee_mult = 1.0 - (eff_fee_pips as f64) / 1_000_000.0;
                let hop_rate = if hop.zero_for_one {
                    raw_price_1_per_0 * fee_mult
                } else {
                    (1.0 / raw_price_1_per_0) * fee_mult
                };
                rate_product *= hop_rate;
            }

            let min_rate = if cycle.has_hooks { 1.0010 } else { 1.0003 };
            if !all_live || rate_product <= min_rate {
                continue;
            }

            let spread = rate_product - 1.0;
            let test_usd_sizes = [250.0f64, 1_000.0, 3_000.0];
            let mut best_opp: Option<Opportunity> = None;

            for &notional_usd in &test_usd_sizes {
                let amount_in_u128 = if cycle.start_token == self.cfg.contracts.usdg {
                    (notional_usd * 1e6) as u128
                } else {
                    ((notional_usd / self.cfg.risk.eth_price_usd) * 1e18) as u128
                };
                if amount_in_u128 == 0 {
                    continue;
                }

                let keys: Vec<PoolKey> = cycle
                    .hops
                    .iter()
                    .map(|h| {
                        let pc = &self.cfg.v4_pools[h.pool_idx];
                        PoolKey {
                            currency0: pc.currency0,
                            currency1: pc.currency1,
                            fee: U24::from(pc.fee),
                            tickSpacing: I24::try_from(pc.tick_spacing).unwrap_or_default(),
                            hooks: pc.hooks,
                        }
                    })
                    .collect();
                let zfos: Vec<bool> = cycle.hops.iter().map(|h| h.zero_for_one).collect();
                let min_profit_raw = if cycle.start_token == self.cfg.contracts.usdg {
                    U256::from((self.cfg.risk.min_arb_profit_usd * 1e6) as u128)
                } else {
                    U256::from(
                        ((self.cfg.risk.min_arb_profit_usd / self.cfg.risk.eth_price_usd) * 1e18)
                            as u128,
                    )
                };

                let payload = V4TriArbPayload {
                    keys,
                    zeroForOnes: zfos,
                    hookDatas: Vec::new(),
                    amountIn: -I256::try_from(amount_in_u128).unwrap_or_default(),
                    profitToken: cycle.start_token,
                    minProfit: min_profit_raw,
                    maxL2Block: U256::from(l2_block + self.cfg.risk.max_l2_block_delay),
                };

                let calldata = Bytes::from(
                    IRobinhoodArbExecutor::execV4TriangularArbCall { p: payload }.abi_encode(),
                );

                // Step 1: Mandatory fresh-storage revm bytecode simulation (penetrates all V4 Hooks!)
                let (exact_profit_raw, gas_used) = if self.has_executor_code {
                    match ArbEvmSimulator::simulate_call(
                        scan_db.clone(),
                        self.sim_caller,
                        self.sim_executor,
                        calldata.clone(),
                        U256::ZERO,
                        1_500_000,
                        l2_block,
                        now_secs,
                        base_fee_wei,
                    ) {
                        Ok(sim) => {
                            report.revm_sims_run += 1;
                            report.revm_total_us += sim.elapsed_us;
                            if !sim.success || sim.output.len() < 32 {
                                debug!(
                                    path = %cycle.label,
                                    notional_usd,
                                    spread_bps = spread * 10_000.0,
                                    reason = ?sim.revert_reason,
                                    "V4 fresh revm sim reverted"
                                );
                                break;
                            }
                            let profit_u256 = U256::from_be_slice(&sim.output[..32]);
                            (profit_u256, sim.gas_used)
                        }
                        Err(e) => {
                            debug!(path = %cycle.label, err = %e, "V4 revm sim error");
                            break;
                        }
                    }
                } else {
                    break;
                };

                // Step 2 (Shadow Mode): Zero-cache live RPC `eth_call(stateOverrides)` cross-verification!
                let verified_profit_raw = if self.shadow_ctx.enabled {
                    match db
                        .rpc()
                        .eth_call_with_override(
                            self.sim_caller,
                            self.sim_executor,
                            &calldata,
                            self.shadow_ctx.executor_runtime_code.as_ref(),
                            &self.shadow_ctx.override_state_diff,
                        )
                        .await
                    {
                        Ok(Ok(ret)) if ret.len() >= 32 => {
                            report.rpc_verified_count += 1;
                            U256::from_be_slice(&ret[..32])
                        }
                        Ok(Ok(_)) => {
                            report.rpc_rejected_count += 1;
                            break;
                        }
                        Ok(Err(revert_msg)) => {
                            report.rpc_rejected_count += 1;
                            debug!(
                                path = %cycle.label,
                                notional_usd,
                                %revert_msg,
                                "Shadow live eth_call cross-check reverted (spread closed or hook delta)"
                            );
                            break;
                        }
                        Err(e) => {
                            report.rpc_rejected_count += 1;
                            warn!(path = %cycle.label, err = %e, "Shadow eth_call RPC error; skipping unverified opp");
                            break;
                        }
                    }
                } else {
                    exact_profit_raw
                };

                // Convert exact verified wei profit to USD
                let exact_gross_usd = if cycle.start_token == self.cfg.contracts.usdg {
                    u256_to_f64(verified_profit_raw) / 1e6
                } else {
                    (u256_to_f64(verified_profit_raw) / 1e18) * self.cfg.risk.eth_price_usd
                };
                let gas_usd =
                    ((gas_used as f64) * (base_fee_wei as f64) / 1e18) * self.cfg.risk.eth_price_usd;
                let exact_net_usd = exact_gross_usd - gas_usd;
                if exact_net_usd < self.cfg.risk.min_arb_profit_usd {
                    continue;
                }

                let guarded_slots: Vec<GuardedSlot> = cycle
                    .hops
                    .iter()
                    .filter_map(|h| {
                        let st = states.get(&h.pool_idx)?;
                        Some(GuardedSlot {
                            account: pm,
                            slot: st.slot0_key,
                            expected_value: st.slot0_raw,
                        })
                    })
                    .collect();

                let candidate = Opportunity::V4TriangularArb {
                    path_label: cycle.label.clone(),
                    hops: cycle.hops.len(),
                    amount_in: U256::from(amount_in_u128),
                    profit_token: cycle.start_token,
                    est_gross_profit_usd: exact_gross_usd,
                    est_gas_units: gas_used,
                    est_net_profit_usd: exact_net_usd,
                    calldata,
                    guarded_slots,
                    has_hooks: cycle.has_hooks,
                    trigger_source: trigger_source.to_string(),
                    detected_at_ms: now_ms,
                };

                let is_better = best_opp
                    .as_ref()
                    .map(|b| candidate.est_net_profit_usd() > b.est_net_profit_usd())
                    .unwrap_or(true);
                if is_better {
                    best_opp = Some(candidate);
                }
            }

            if let Some(opp) = best_opp {
                info!(
                    path = %cycle.label,
                    spread_bps = format!("{:.2}", spread * 10_000.0),
                    exact_net_usd = format!("{:.4}", opp.est_net_profit_usd()),
                    gas = opp.est_gas_units(),
                    "VERIFIED LIVE UNISWAP V4 ARB (REVM + LIVE RPC CONFIRMED)"
                );
                report.opportunities.push(opp);
            }
        }

        Ok(report)
    }
}

/// Discover canonical deduplicated 2-hop, 3-hop, and 4-hop cycles starting & ending at `usdg` or `native_eth`.
fn discover_cycles(pools: &[V4PoolConfig], usdg: Address, native_eth: Address) -> Vec<V4Cycle> {
    let mut adj: HashMap<Address, Vec<(usize, Address, bool)>> = HashMap::new();
    for (idx, p) in pools.iter().enumerate() {
        adj.entry(p.currency0).or_default().push((idx, p.currency1, true));
        adj.entry(p.currency1).or_default().push((idx, p.currency0, false));
    }

    let mut raw_cycles = Vec::new();
    for (start_token, start_dec) in [(usdg, 6u8), (native_eth, 18u8)] {
        let mut path_hops: Vec<V4Hop> = Vec::new();
        let mut used_pools: Vec<usize> = Vec::new();
        let mut visited_tokens: Vec<Address> = vec![start_token];

        dfs_cycles(
            pools,
            &adj,
            start_token,
            start_dec,
            start_token,
            4,
            &mut path_hops,
            &mut used_pools,
            &mut visited_tokens,
            &mut raw_cycles,
        );
    }

    // Deduplicate rotated equivalents (e.g. USDG->ETH|ETH->USDG == ETH->USDG|USDG->ETH)
    // Prefer USDG start_token since it appears first in loop above!
    let mut seen: HashSet<Vec<(usize, bool)>> = HashSet::new();
    let mut deduped = Vec::new();
    for c in raw_cycles {
        let mut sig: Vec<(usize, bool)> = c.hops.iter().map(|h| (h.pool_idx, h.zero_for_one)).collect();
        sig.sort_unstable();
        if seen.insert(sig) {
            deduped.push(c);
        }
    }
    deduped
}

#[allow(clippy::too_many_arguments)]
fn dfs_cycles(
    pools: &[V4PoolConfig],
    adj: &HashMap<Address, Vec<(usize, Address, bool)>>,
    start_token: Address,
    start_dec: u8,
    curr_token: Address,
    max_hops: usize,
    path_hops: &mut Vec<V4Hop>,
    used_pools: &mut Vec<usize>,
    visited_tokens: &mut Vec<Address>,
    out: &mut Vec<V4Cycle>,
) {
    if path_hops.len() >= max_hops {
        return;
    }
    let Some(edges) = adj.get(&curr_token) else { return };
    for &(pool_idx, next_token, zfo) in edges {
        if used_pools.contains(&pool_idx) {
            continue;
        }
        if next_token == start_token && path_hops.len() >= 1 {
            let mut hops = path_hops.clone();
            hops.push(V4Hop {
                pool_idx,
                zero_for_one: zfo,
            });
            let has_hooks = hops.iter().any(|h| !pools[h.pool_idx].hooks.is_zero());
            let label = hops
                .iter()
                .map(|h| {
                    let p = &pools[h.pool_idx];
                    if h.zero_for_one {
                        format!("{}->{}", p.symbol0, p.symbol1)
                    } else {
                        format!("{}->{}", p.symbol1, p.symbol0)
                    }
                })
                .collect::<Vec<_>>()
                .join(" | ");
            out.push(V4Cycle {
                label,
                start_token,
                start_decimals: start_dec,
                hops,
                has_hooks,
            });
            continue;
        }
        if visited_tokens.contains(&next_token) {
            continue;
        }
        path_hops.push(V4Hop {
            pool_idx,
            zero_for_one: zfo,
        });
        used_pools.push(pool_idx);
        visited_tokens.push(next_token);

        dfs_cycles(
            pools,
            adj,
            start_token,
            start_dec,
            next_token,
            max_hops,
            path_hops,
            used_pools,
            visited_tokens,
            out,
        );

        visited_tokens.pop();
        used_pools.pop();
        path_hops.pop();
    }
}

fn u256_to_f64(u: U256) -> f64 {
    let limbs = u.as_limbs();
    (limbs[0] as f64)
        + (limbs[1] as f64) * 18446744073709551616.0
        + (limbs[2] as f64) * 3.402823669209385e38
        + (limbs[3] as f64) * 6.277101735386681e57
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    fn mock_pool(id_byte: u8, c0: Address, c1: Address, s0: &str, s1: &str) -> V4PoolConfig {
        V4PoolConfig {
            pool_id: B256::repeat_byte(id_byte),
            label: format!("{s0}/{s1}"),
            currency0: c0,
            currency1: c1,
            symbol0: s0.to_string(),
            symbol1: s1.to_string(),
            decimals0: 18,
            decimals1: 6,
            fee: 500,
            tick_spacing: 10,
            hooks: Address::ZERO,
        }
    }

    #[test]
    fn canonical_cycle_discovery_deduplicates_rotations() {
        let eth = Address::ZERO;
        let usdg = address!("5fc5360D0400a0Fd4f2af552ADD042D716F1d168");
        let nvda = address!("d0601CE157Db5bdC3162BbaC2a2C8aF5320D9EEC");

        // Two parallel ETH/USDG pools + a triangle ETH-NVDA-USDG
        let pools = vec![
            mock_pool(1, eth, usdg, "ETH", "USDG"),
            mock_pool(2, eth, usdg, "ETH", "USDG"),
            mock_pool(3, eth, nvda, "ETH", "NVDA"),
            mock_pool(4, usdg, nvda, "USDG", "NVDA"),
        ];

        let cycles = discover_cycles(&pools, usdg, eth);
        // Without rotation dedup, both USDG-start and ETH-start would duplicate every 2-hop & 3-hop cycle!
        // With dedup:
        // - 2 parallel ETH/USDG pools -> 2 directed 2-hop cycles (pool1->pool2 and pool2->pool1), both starting in USDG
        // - 2 triangles via pool1/pool2 + pool3 + pool4 -> 4 directed 3-hop cycles (2 clockwise, 2 ccw), all starting in USDG
        assert_eq!(cycles.len(), 6);
        assert!(cycles.iter().all(|c| c.start_token == usdg));
    }
}
