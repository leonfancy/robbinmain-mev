use crate::abi::{
    IMorphoIrm, IMorphoOracle, IMorphoView, IRobinhoodArbExecutor, LiquidatePayload, Market,
    MarketParams, PoolKey, SwapLeg,
};
use crate::v4_arb::ShadowVerifyContext;
use alloy::primitives::{Address, B256, Bytes, U256, aliases::{I24, U24}};
use alloy::sol_types::SolCall;
use rh_common::{
    BotConfig, GuardedSlot, MorphoMarketConfig, Opportunity, WAD, compute_health_factor,
    liquidation_bonus_pct, morpho_position_borrow_collateral_slot, pack_morpho_borrow_collateral,
    solve_accrue_liquidation_timestamp, to_assets_up,
};
use rh_state::{ArbEvmSimulator, CachedRpcDb, StockWhitelist};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct MorphoPositionStatus {
    pub market_id: B256,
    pub market_label: String,
    pub borrower: Address,
    pub health_factor: f64,
    pub debt_usd: f64,
    pub lltv_pct: f64,
    pub predicted_liq_ts: Option<u64>,
    pub predicted_liq_in_hours: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct MorphoScanReport {
    pub risky_positions: Vec<MorphoPositionStatus>,
    pub opportunities: Vec<Opportunity>,
    pub revm_sims_run: u64,
    pub revm_total_us: u64,
    pub rpc_verified_count: u64,
    pub rpc_rejected_count: u64,
}

#[derive(Clone)]
struct LiveMarketState {
    cfg: MorphoMarketConfig,
    lltv_u128: u128,
    market: Market,
    oracle_price: U256,
    borrow_rate_per_sec: u128,
}

/// Morpho Blue Zero-Capital Atomic Liquidation Strategy:
/// - Tracks all configured markets & active borrowers (seeded + live Feed discovery)
/// - Computes exact live Health Factors & `accrueInterest` critical liquidation timestamp `T_liq`
/// - Builds multi-pool exit routes + `knownAccounts` conditional storage guards
/// - Simulates liquidation calldata through Arbitrum-aware `revm` before emitting opportunities
pub struct MorphoStrategy {
    cfg: BotConfig,
    borrowers_by_market: HashMap<B256, HashSet<Address>>,
    sim_executor: Address,
    sim_caller: Address,
    has_executor_code: bool,
    shadow_ctx: ShadowVerifyContext,
}

impl MorphoStrategy {
    pub fn new(
        cfg: BotConfig,
        sim_executor: Address,
        sim_caller: Address,
        has_executor_code: bool,
        shadow_ctx: ShadowVerifyContext,
    ) -> Self {
        let mut borrowers_by_market: HashMap<B256, HashSet<Address>> = HashMap::new();
        for m in &cfg.morpho_markets {
            borrowers_by_market.entry(m.id).or_default();
        }
        for sb in &cfg.seed_borrowers {
            borrowers_by_market
                .entry(sb.market_id)
                .or_default()
                .insert(sb.borrower);
        }
        Self {
            cfg,
            borrowers_by_market,
            sim_executor,
            sim_caller,
            has_executor_code,
            shadow_ctx,
        }
    }

    pub fn track_borrower(&mut self, market_id: B256, borrower: Address) {
        self.borrowers_by_market
            .entry(market_id)
            .or_default()
            .insert(borrower);
    }

    pub fn watched_oracles(&self) -> HashSet<Address> {
        self.cfg.morpho_markets.iter().map(|m| m.oracle).collect()
    }

    /// Execute one batched on-chain scan across all tracked Morpho markets and borrowers.
    pub async fn scan(
        &self,
        db: &CachedRpcDb,
        whitelist: &StockWhitelist,
        l2_block: u64,
        base_fee_wei: u128,
        trigger_source: &str,
    ) -> anyhow::Result<MorphoScanReport> {
        let rpc = db.rpc();
        let morpho_addr = self.cfg.contracts.morpho;
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        // Batch 1: market(id) + oracle.price() for all configured markets
        let mut mkt_calls: Vec<(String, Value)> = Vec::with_capacity(self.cfg.morpho_markets.len() * 2);
        for m in &self.cfg.morpho_markets {
            let m_cd = IMorphoView::marketCall { id: m.id }.abi_encode();
            let p_cd = IMorphoOracle::priceCall {}.abi_encode();
            mkt_calls.push((
                "eth_call".to_string(),
                json!([{"to": format!("{morpho_addr:#x}"), "data": format!("0x{}", hex::encode(m_cd))}, "latest"]),
            ));
            mkt_calls.push((
                "eth_call".to_string(),
                json!([{"to": format!("{:#x}", m.oracle), "data": format!("0x{}", hex::encode(p_cd))}, "latest"]),
            ));
        }

        let mkt_res = rpc.batch(&mkt_calls).await?;
        let mut live_markets: HashMap<B256, LiveMarketState> = HashMap::new();
        let mut irm_calls: Vec<(String, Value)> = Vec::new();
        let mut irm_mkt_ids: Vec<B256> = Vec::new();

        for (i, mcfg) in self.cfg.morpho_markets.iter().enumerate() {
            let Some(m_hex) = mkt_res.get(2 * i).and_then(|v| v.as_ref()).and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(p_hex) = mkt_res.get(2 * i + 1).and_then(|v| v.as_ref()).and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(m_bytes) = hex::decode(m_hex.trim_start_matches("0x")) else { continue };
            let Ok(p_bytes) = hex::decode(p_hex.trim_start_matches("0x")) else { continue };
            let Ok(market) = IMorphoView::marketCall::abi_decode_returns(&m_bytes) else { continue };
            let Ok(price) = IMorphoOracle::priceCall::abi_decode_returns(&p_bytes) else { continue };
            let Ok(lltv_u256) = mcfg.lltv_u256() else { continue };
            let lltv_u128 = lltv_u256.to::<u128>();

            if !mcfg.irm.is_zero() {
                let mp = MarketParams {
                    loanToken: mcfg.loan_token,
                    collateralToken: mcfg.collateral_token,
                    oracle: mcfg.oracle,
                    irm: mcfg.irm,
                    lltv: lltv_u256,
                };
                let irm_cd = IMorphoIrm::borrowRateViewCall {
                    marketParams: mp,
                    market: market.clone(),
                }
                .abi_encode();
                irm_calls.push((
                    "eth_call".to_string(),
                    json!([{"to": format!("{:#x}", mcfg.irm), "data": format!("0x{}", hex::encode(irm_cd))}, "latest"]),
                ));
                irm_mkt_ids.push(mcfg.id);
            }

            live_markets.insert(
                mcfg.id,
                LiveMarketState {
                    cfg: mcfg.clone(),
                    lltv_u128,
                    market,
                    oracle_price: price,
                    borrow_rate_per_sec: 0,
                },
            );
        }

        // Batch 2: AdaptiveCurveIRM borrowRateView + all tracked borrower positions
        let mut pos_pairs: Vec<(B256, Address)> = Vec::new();
        for (mid, users) in &self.borrowers_by_market {
            if live_markets.contains_key(mid) {
                for &u in users {
                    pos_pairs.push((*mid, u));
                }
            }
        }

        let mut batch2 = irm_calls;
        let pos_offset = batch2.len();
        for &(mid, user) in &pos_pairs {
            let p_cd = IMorphoView::positionCall { id: mid, user }.abi_encode();
            batch2.push((
                "eth_call".to_string(),
                json!([{"to": format!("{morpho_addr:#x}"), "data": format!("0x{}", hex::encode(p_cd))}, "latest"]),
            ));
        }

        let res2 = rpc.batch(&batch2).await?;

        // Fill borrow rates
        for (i, mid) in irm_mkt_ids.iter().enumerate() {
            if let Some(hex_s) = res2.get(i).and_then(|v| v.as_ref()).and_then(|v| v.as_str()) {
                if let Ok(raw) = hex::decode(hex_s.trim_start_matches("0x")) {
                    if let Ok(rate) = IMorphoIrm::borrowRateViewCall::abi_decode_returns(&raw) {
                        if let Some(lm) = live_markets.get_mut(mid) {
                            lm.borrow_rate_per_sec = rate.to::<u128>();
                        }
                    }
                }
            }
        }

        let mut report = MorphoScanReport::default();

        for (idx, &(mid, borrower)) in pos_pairs.iter().enumerate() {
            let Some(hex_s) = res2
                .get(pos_offset + idx)
                .and_then(|v| v.as_ref())
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let Ok(raw) = hex::decode(hex_s.trim_start_matches("0x")) else { continue };
            let Ok(pos) = IMorphoView::positionCall::abi_decode_returns(&raw) else { continue };
            if pos.borrowShares == 0 {
                continue;
            }
            let Some(lm) = live_markets.get(&mid) else { continue };

            // Project totalBorrowAssets up to `now_secs` using exact Morpho Taylor compounding
            let elapsed = now_secs.saturating_sub(lm.market.lastUpdate as u64);
            let live_tot_borrow = rh_common::project_total_borrow_assets(
                lm.market.totalBorrowAssets,
                lm.borrow_rate_per_sec,
                elapsed,
            );

            let Some(hf) = compute_health_factor(
                pos.collateral,
                pos.borrowShares,
                live_tot_borrow,
                lm.market.totalBorrowShares,
                lm.oracle_price,
                lm.lltv_u128,
            ) else {
                continue;
            };

            let debt_assets = to_assets_up(
                pos.borrowShares,
                live_tot_borrow,
                lm.market.totalBorrowShares,
            );
            let debt_usd = (debt_assets as f64) / 10f64.powi(lm.cfg.loan_decimals as i32);

            // Solve exact timestamp T_liq when interest accrual pushes HF strictly below 1.000
            let predicted_liq_ts = solve_accrue_liquidation_timestamp(
                pos.collateral,
                pos.borrowShares,
                lm.market.totalBorrowAssets,
                lm.market.totalBorrowShares,
                lm.market.lastUpdate as u64,
                lm.borrow_rate_per_sec,
                lm.oracle_price,
                lm.lltv_u128,
                30 * 86_400, // 30-day horizon
            );
            let predicted_liq_in_hours = predicted_liq_ts.map(|t| {
                if t <= now_secs {
                    0.0
                } else {
                    (t - now_secs) as f64 / 3600.0
                }
            });

            if hf <= 1.08 && debt_usd >= 100.0 {
                report.risky_positions.push(MorphoPositionStatus {
                    market_id: mid,
                    market_label: lm.cfg.label.clone(),
                    borrower,
                    health_factor: hf,
                    debt_usd,
                    lltv_pct: (lm.lltv_u128 as f64) / (WAD as f64) * 100.0,
                    predicted_liq_ts,
                    predicted_liq_in_hours,
                });
            }

            // Trigger liquidation evaluation if HF < 1.000 OR predicted within next 3 seconds!
            let imminent_accrue = predicted_liq_ts
                .map(|t| t <= now_secs.saturating_add(3))
                .unwrap_or(false);

            if hf < 1.0 || imminent_accrue {
                let bonus_pct = liquidation_bonus_pct(lm.lltv_u128);
                // Conservative optimal partial liquidation cap ($50k equivalent) to minimize DEX slippage
                let max_chunk_usd = debt_usd.min(50_000.0);
                let chunk_ratio = (max_chunk_usd / debt_usd.max(1.0)).clamp(0.05, 1.0);
                let seized_u128 = ((pos.collateral as f64) * chunk_ratio).floor() as u128;
                if seized_u128 == 0 {
                    continue;
                }

                let est_gross_usd = max_chunk_usd * bonus_pct;
                // Estimate conservative 0.45% DEX execution + slippage drag before revm check
                let est_slippage_usd = max_chunk_usd * 0.0045;
                let mut est_gas_units = 380_000u64;
                let gas_usd =
                    ((est_gas_units as f64) * (base_fee_wei as f64) / 1e18) * self.cfg.risk.eth_price_usd;
                let est_net_usd = est_gross_usd - est_slippage_usd - gas_usd;

                if est_net_usd < self.cfg.risk.min_liq_profit_usd {
                    debug!(
                        market = %lm.cfg.label,
                        %borrower,
                        hf,
                        est_net_usd,
                        "Liquidatable position below min_liq_profit_usd"
                    );
                    continue;
                }

                let check_stock_pause = whitelist.is_official_stock(&lm.cfg.collateral_token);
                let exit_legs = self.build_exit_legs(lm.cfg.collateral_token, lm.cfg.loan_token);
                if exit_legs.is_empty() {
                    warn!(
                        market = %lm.cfg.label,
                        %borrower,
                        hf,
                        debt_usd,
                        "Liquidatable position found but no configured DEX exit leg yet!"
                    );
                    continue;
                }

                let min_profit_raw = U256::from(
                    ((self.cfg.risk.min_liq_profit_usd * 0.5)
                        * 10f64.powi(lm.cfg.loan_decimals as i32)) as u128,
                );
                let payload = LiquidatePayload {
                    market: MarketParams {
                        loanToken: lm.cfg.loan_token,
                        collateralToken: lm.cfg.collateral_token,
                        oracle: lm.cfg.oracle,
                        irm: lm.cfg.irm,
                        lltv: U256::from(lm.lltv_u128),
                    },
                    borrower,
                    seizedAssets: U256::from(seized_u128),
                    repaidShares: U256::ZERO,
                    minProfit: min_profit_raw,
                    maxL2Block: U256::from(l2_block + self.cfg.risk.max_l2_block_delay),
                    checkStockPause: check_stock_pause,
                    exitLegs: exit_legs,
                };

                let calldata = Bytes::from(
                    IRobinhoodArbExecutor::execMorphoLiquidationCall { p: payload }.abi_encode(),
                );

                // Run fresh-storage Arbitrum-aware revm bytecode simulation + live RPC cross-check
                let mut exact_gross_usd = est_gross_usd;
                let mut exact_net_usd = est_net_usd;
                if self.has_executor_code && hf < 1.0 {
                    let scan_db = db.fresh_storage_view(&self.shadow_ctx.pinned_slots);
                    match ArbEvmSimulator::simulate_call(
                        scan_db,
                        self.sim_caller,
                        self.sim_executor,
                        calldata.clone(),
                        U256::ZERO,
                        2_500_000,
                        l2_block,
                        now_secs,
                        base_fee_wei,
                    ) {
                        Ok(sim) => {
                            report.revm_sims_run += 1;
                            report.revm_total_us += sim.elapsed_us;
                            if !sim.success || sim.output.len() < 32 {
                                debug!(
                                    market = %lm.cfg.label,
                                    %borrower,
                                    reason = ?sim.revert_reason,
                                    "revm liquidation sim reverted"
                                );
                                continue;
                            }
                            let mut exact_raw = U256::from_be_slice(&sim.output[..32]);
                            if self.shadow_ctx.enabled {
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
                                        exact_raw = U256::from_be_slice(&ret[..32]);
                                    }
                                    Ok(Ok(_)) => {
                                        report.rpc_rejected_count += 1;
                                        continue;
                                    }
                                    Ok(Err(revert_msg)) => {
                                        report.rpc_rejected_count += 1;
                                        debug!(
                                            market = %lm.cfg.label,
                                            %borrower,
                                            %revert_msg,
                                            "Shadow live eth_call Morpho cross-check reverted"
                                        );
                                        continue;
                                    }
                                    Err(e) => {
                                        report.rpc_rejected_count += 1;
                                        warn!(market = %lm.cfg.label, err = %e, "Shadow Morpho eth_call RPC error");
                                        continue;
                                    }
                                }
                            }
                            est_gas_units = sim.gas_used;
                            exact_gross_usd =
                                (exact_raw.to::<u128>() as f64) / 10f64.powi(lm.cfg.loan_decimals as i32);
                            let exact_gas_usd = ((est_gas_units as f64) * (base_fee_wei as f64)
                                / 1e18)
                                * self.cfg.risk.eth_price_usd;
                            exact_net_usd = exact_gross_usd - exact_gas_usd;
                            if exact_net_usd < self.cfg.risk.min_liq_profit_usd {
                                continue;
                            }
                        }
                        Err(e) => {
                            warn!(err = %e, "revm liquidation sim error");
                            continue;
                        }
                    }
                }

                // Bind `knownAccounts` to Morpho's exact packed (borrowShares, collateral) slot!
                let pos_slot = morpho_position_borrow_collateral_slot(mid, borrower);
                let expected_word = pack_morpho_borrow_collateral(pos.borrowShares, pos.collateral);
                let guarded_slots = vec![GuardedSlot {
                    account: morpho_addr,
                    slot: pos_slot,
                    expected_value: expected_word,
                }];

                info!(
                    market = %lm.cfg.label,
                    %borrower,
                    hf,
                    debt_usd,
                    exact_net_usd,
                    "MORPHO LIQUIDATION OPPORTUNITY DETECTED"
                );

                report.opportunities.push(Opportunity::MorphoLiquidation {
                    market_id: mid,
                    market_label: lm.cfg.label.clone(),
                    borrower,
                    health_factor: hf,
                    seized_assets: U256::from(seized_u128),
                    est_gross_profit_usd: exact_gross_usd,
                    est_gas_units,
                    est_net_profit_usd: exact_net_usd,
                    calldata,
                    guarded_slots,
                    predicted_liq_ts,
                    trigger_source: trigger_source.to_string(),
                    detected_at_ms: now_ms,
                });
            }
        }

        report
            .risky_positions
            .sort_by(|a, b| a.health_factor.total_cmp(&b.health_factor));
        Ok(report)
    }

    /// Build direct V3/CL + V4 (1-hop / 2-hop) exit legs converting `collateral -> loan_token`.
    /// Forensics on Chain 4663 show large stock/WETH Morpho liquidations ($12k-$20k net) exit primarily via deep V3/Aero pools.
    fn build_exit_legs(&self, collateral: Address, loan_token: Address) -> Vec<SwapLeg> {
        let mut legs = Vec::new();

        // 1) Prefer verified direct V3/Aero/Ramses CL exit pools when token0/token1 match
        for p in &self.cfg.v3_exit_pools {
            if let (Some(t0), Some(t1)) = (p.token0, p.token1) {
                let matched = (t0 == collateral && t1 == loan_token)
                    || (t1 == collateral && t0 == loan_token);
                if matched {
                    legs.push(SwapLeg {
                        kind: 1, // V3_CL_EXACT_IN
                        bps: 10_000,
                        tokenIn: collateral,
                        tokenOut: loan_token,
                        target: p.address,
                        zeroForOne: collateral < loan_token,
                        v4Keys: Vec::new(),
                        v4ZeroForOnes: Vec::new(),
                        v4HookDatas: Vec::new(),
                        rawCallData: Bytes::new(),
                        needsApprove: false,
                    });
                    return legs;
                }
            }
        }

        // 2) Match direct V4 pool (accounting for WETH <-> native ETH address(0))
        let col_match = |c: Address| {
            c == collateral || (collateral == self.cfg.contracts.weth && c.is_zero())
        };
        let loan_match = |c: Address| {
            c == loan_token || (loan_token == self.cfg.contracts.weth && c.is_zero())
        };

        for p in &self.cfg.v4_pools {
            let (matched, zfo) = if col_match(p.currency0) && loan_match(p.currency1) {
                (true, true)
            } else if col_match(p.currency1) && loan_match(p.currency0) {
                (true, false)
            } else {
                (false, false)
            };

            if matched {
                legs.push(SwapLeg {
                    kind: 0, // V4_MULTI_HOP
                    bps: 10_000,
                    tokenIn: collateral,
                    tokenOut: loan_token,
                    target: Address::ZERO,
                    zeroForOne: false,
                    v4Keys: vec![PoolKey {
                        currency0: p.currency0,
                        currency1: p.currency1,
                        fee: U24::from(p.fee),
                        tickSpacing: I24::try_from(p.tick_spacing).unwrap_or_default(),
                        hooks: p.hooks,
                    }],
                    v4ZeroForOnes: vec![zfo],
                    v4HookDatas: Vec::new(),
                    rawCallData: Bytes::new(),
                    needsApprove: false,
                });
                break;
            }
        }

        // If no direct pool, check 2-hop via SPY (e.g. NVDA/GOOGL/MU -> SPY -> USDG)
        if legs.is_empty() {
            for p1 in &self.cfg.v4_pools {
                let (mid_tok, zfo1) = if col_match(p1.currency0) {
                    (p1.currency1, true)
                } else if col_match(p1.currency1) {
                    (p1.currency0, false)
                } else {
                    continue;
                };
                for p2 in &self.cfg.v4_pools {
                    if p2.pool_id == p1.pool_id {
                        continue;
                    }
                    let (ok2, zfo2) = if p2.currency0 == mid_tok && loan_match(p2.currency1) {
                        (true, true)
                    } else if p2.currency1 == mid_tok && loan_match(p2.currency0) {
                        (true, false)
                    } else {
                        (false, false)
                    };
                    if ok2 {
                        legs.push(SwapLeg {
                            kind: 0,
                            bps: 10_000,
                            tokenIn: collateral,
                            tokenOut: loan_token,
                            target: Address::ZERO,
                            zeroForOne: false,
                            v4Keys: vec![
                                PoolKey {
                                    currency0: p1.currency0,
                                    currency1: p1.currency1,
                                    fee: U24::from(p1.fee),
                                    tickSpacing: I24::try_from(p1.tick_spacing).unwrap_or_default(),
                                    hooks: p1.hooks,
                                },
                                PoolKey {
                                    currency0: p2.currency0,
                                    currency1: p2.currency1,
                                    fee: U24::from(p2.fee),
                                    tickSpacing: I24::try_from(p2.tick_spacing).unwrap_or_default(),
                                    hooks: p2.hooks,
                                },
                            ],
                            v4ZeroForOnes: vec![zfo1, zfo2],
                            v4HookDatas: Vec::new(),
                            rawCallData: Bytes::new(),
                            needsApprove: false,
                        });
                        return legs;
                    }
                }
            }
        }
        legs
    }
}
