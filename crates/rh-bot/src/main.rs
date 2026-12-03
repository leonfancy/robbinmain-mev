use alloy::primitives::{Address, B256, Bytes, U256, address};
use axum::{Json, Router, extract::State, routing::get};
use clap::Parser;
use rh_common::{ARB_GAS_INFO, BotConfig, Opportunity};
use rh_executor::{
    MultiEoaNoncePool, OrderingPolicy, RecordOutcome, SequencerSubmitter, ShadowMetrics,
    ShadowRecorder, ShadowSummary, SubmitOutcome,
};
use rh_feed::{FeedFrameEvent, spawn_dual_feed};
use rh_state::{CachedRpcDb, RpcClient, StockWhitelist};
use rh_strategy::{MorphoStrategy, ShadowVerifyContext, V4ArbStrategy};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

const SHADOW_SIM_EXECUTOR: Address = address!("00000000000000000000000000000052484d4556");
const SHADOW_SIM_CALLER: Address = address!("000000000000000000000000000000000000C0DE");

#[derive(Debug, Parser)]
#[command(name = "rh-bot", about = "Robinhood Chain (4663) Zero-Capital Atomic Arbitrage & Morpho Liquidation Engine")]
struct Cli {
    /// Path to verified Chain 4663 TOML config
    #[arg(long, default_value = "config/mainnet_4663.toml")]
    config: PathBuf,

    /// Force Shadow Mode (dry run — zero on-chain tx submission)
    #[arg(long, default_value_t = false)]
    shadow: bool,

    /// Explicitly enable live tx submission (requires RH_HOT_KEYS & deployed contracts.executor)
    #[arg(long, default_value_t = false)]
    live: bool,

    /// Optional path to Foundry compiled RobinhoodArbExecutor JSON artifact for Shadow Mode revm simulation
    #[arg(long, default_value = "contracts/out/RobinhoodArbExecutor.sol/RobinhoodArbExecutor.json")]
    executor_artifact: PathBuf,

    /// Path to Shadow Mode JSONL opportunity log
    #[arg(long, default_value = "logs/shadow_opportunities.jsonl")]
    shadow_log: PathBuf,

    /// HTTP telemetry bind address (/status & /health)
    #[arg(long, default_value = "127.0.0.1:9108")]
    metrics_addr: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let cfg = BotConfig::load(&cli.config)?;
    let shadow_mode = if cli.shadow {
        true
    } else if cli.live {
        false
    } else {
        cfg.risk.shadow_mode
    };

    info!(
        chain_id = cfg.network.chain_id,
        shadow_mode,
        rpc = %cfg.network.rpc_url,
        sequencer = %cfg.network.sequencer_url,
        morpho_markets = cfg.morpho_markets.len(),
        seed_borrowers = cfg.seed_borrowers.len(),
        v4_pools = cfg.v4_pools.len(),
        "Starting Robinhood Chain MEV Engine (rh-bot)"
    );

    let rpc = RpcClient::new(cfg.network.rpc_url.clone())?;
    let db = CachedRpcDb::new(rpc.clone());

    // Resolve executor address & inject compiled runtime bytecode for Shadow Mode revm + live eth_call verification
    let (sim_executor, sim_caller, has_executor_code, shadow_ctx) =
        if !cfg.contracts.executor.is_zero() {
            (
                cfg.contracts.executor,
                SHADOW_SIM_CALLER,
                true,
                ShadowVerifyContext {
                    enabled: shadow_mode,
                    executor_runtime_code: None,
                    pinned_slots: Vec::new(),
                    override_state_diff: Vec::new(),
                },
            )
        } else if let Some(runtime_code) = load_foundry_deployed_bytecode(&cli.executor_artifact) {
            info!(
                bytes = runtime_code.len(),
                addr = %SHADOW_SIM_EXECUTOR,
                "Loaded RobinhoodArbExecutor compiled runtime bytecode into revm & live eth_call override"
            );
            db.insert_account(
                SHADOW_SIM_EXECUTOR,
                U256::ZERO,
                1,
                runtime_code.clone(),
            );
            db.insert_account(
                SHADOW_SIM_CALLER,
                U256::from(10_000_000_000_000_000_000u128),
                0,
                Bytes::new(),
            );
            let op_slot = mapping_slot_address(SHADOW_SIM_CALLER, 0);
            db.insert_storage(SHADOW_SIM_EXECUTOR, op_slot, U256::from(1u64));
            let op_slot_b256 = B256::from(op_slot.to_be_bytes::<32>());
            let one_b256 = B256::from(U256::from(1u64).to_be_bytes::<32>());
            (
                SHADOW_SIM_EXECUTOR,
                SHADOW_SIM_CALLER,
                true,
                ShadowVerifyContext {
                    enabled: shadow_mode,
                    executor_runtime_code: Some(runtime_code),
                    pinned_slots: vec![(SHADOW_SIM_EXECUTOR, op_slot, U256::from(1u64))],
                    override_state_diff: vec![(op_slot_b256, one_b256)],
                },
            )
        } else {
            warn!(
                artifact = %cli.executor_artifact.display(),
                "No deployed executor or Foundry artifact found; revm executor simulation disabled"
            );
            (
                Address::ZERO,
                SHADOW_SIM_CALLER,
                false,
                ShadowVerifyContext::default(),
            )
        };

    // Initialize hot EOA wallet pool (empty in Shadow Mode)
    let nonce_pool = if shadow_mode {
        MultiEoaNoncePool::empty()
    } else {
        let keys_raw = std::env::var("RH_HOT_KEYS").unwrap_or_default();
        let keys: Vec<String> = keys_raw.split(',').map(|s| s.to_string()).collect();
        let pool = MultiEoaNoncePool::from_hex_keys(&keys)?;
        anyhow::ensure!(
            !pool.is_empty(),
            "Live mode requires RH_HOT_KEYS env var with at least one funded EOA private key"
        );
        anyhow::ensure!(
            !cfg.contracts.executor.is_zero(),
            "Live mode requires deployed contracts.executor address in config"
        );
        for addr in pool.addresses() {
            let n = rpc.eth_get_nonce(addr).await?;
            pool.set_initial_nonce(addr, n);
            info!(eoa = %addr, nonce = n, "Synced live hot wallet nonce");
        }
        pool
    };

    let policy = Arc::new(OrderingPolicy::new(6000)); // 60% marginal EV share if PGA activates
    let submitter = Arc::new(SequencerSubmitter::new(
        cfg.network.sequencer_url.clone(),
        cfg.network.chain_id,
        cfg.risk.max_consecutive_reverts,
    )?);
    let metrics = Arc::new(ShadowMetrics::new(shadow_mode));
    let recorder = Arc::new(ShadowRecorder::open(&cli.shadow_log)?);
    let whitelist = StockWhitelist::new(cfg.network.assets_api_url.clone())?;

    // Initial synchronous warmup: fetch official /rhj/assets whitelist & latest L2 block/fees
    match whitelist.refresh().await {
        Ok((cnt, pending)) => {
            let mut g = metrics.inner.lock();
            g.whitelist_stock_count = cnt;
            g.pending_erc8056_actions = pending.len();
        }
        Err(e) => warn!(err = %e, "Initial /rhj/assets whitelist fetch failed"),
    }

    if let Ok(blk) = rpc.eth_block_number().await {
        metrics.latest_feed_seq.store(blk, Ordering::Relaxed);
        info!(l2_block = blk, "Synced initial L2 block height");
    }
    refresh_fees(&rpc, &policy, &metrics).await;

    // Start HTTP /status & /health telemetry endpoint
    let metrics_http = Arc::clone(&metrics);
    let bind_addr = cli.metrics_addr.clone();
    tokio::spawn(async move {
        let app = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/status", get(status_handler))
            .with_state(metrics_http);
        match tokio::net::TcpListener::bind(&bind_addr).await {
            Ok(listener) => {
                info!(addr = %bind_addr, "Telemetry HTTP server listening (/status, /health)");
                if let Err(e) = axum::serve(listener, app).await {
                    error!(err = %e, "Telemetry HTTP server error");
                }
            }
            Err(e) => warn!(addr = %bind_addr, err = %e, "Failed to bind telemetry HTTP server"),
        }
    });

    // Spawn Dual Sequencer Feed (primary + delayed failover, permessage-deflate active)
    let (feed_tx, mut feed_rx) = mpsc::channel::<FeedFrameEvent>(2048);
    spawn_dual_feed(
        cfg.network.feed_url.clone(),
        Some(cfg.network.delayed_feed_url.clone()),
        cfg.network.chain_id,
        feed_tx,
    );

    // Spawn periodic Fee/PGA monitor (every 10s)
    {
        let rpc_f = rpc.clone();
        let pol_f = Arc::clone(&policy);
        let met_f = Arc::clone(&metrics);
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(10));
            loop {
                iv.tick().await;
                refresh_fees(&rpc_f, &pol_f, &met_f).await;
            }
        });
    }

    // Spawn periodic /rhj/assets ERC-8056 whitelist & corporate action monitor
    {
        let wl = whitelist.clone();
        let met_w = Arc::clone(&metrics);
        let secs = cfg.risk.whitelist_refresh_secs.max(60);
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(secs));
            iv.tick().await; // skip immediate (already ran)
            loop {
                iv.tick().await;
                if let Ok((cnt, pending)) = wl.refresh().await {
                    let mut g = met_w.inner.lock();
                    g.whitelist_stock_count = cnt;
                    g.pending_erc8056_actions = pending.len();
                }
            }
        });
    }

    // Build strategy engines
    let morpho_strat = Arc::new(MorphoStrategy::new(
        cfg.clone(),
        sim_executor,
        sim_caller,
        has_executor_code,
        shadow_ctx.clone(),
    ));
    let v4_strat = Arc::new(V4ArbStrategy::new(
        cfg.clone(),
        sim_executor,
        sim_caller,
        has_executor_code,
        shadow_ctx,
    ));

    let watched_oracles = morpho_strat.watched_oracles();
    let morpho_addr = cfg.contracts.morpho;
    let steakhouse_addr = cfg.contracts.steakhouse_vault;
    let v4_pm_addr = cfg.contracts.uni_v4_pool_manager;
    let v4_posm_addr = cfg.contracts.uni_v4_position_manager;

    // Empirically verified top live V4/V3 routers & aggregators on Robinhood Chain 4663
    // (Retail swaps call routers, NOT PoolManager directly!)
    let watched_v4_routers: std::collections::HashSet<Address> = [
        v4_pm_addr,
        v4_posm_addr,
        address!("8876789976decbfcbbbe364623c63652db8c0904"),
        address!("53bf6b0684ec7ef91e1387da3d1a1769bc5a6f77"),
        address!("29d8d0a5c38716ebb4ae1786a46cf0ab74d480db"),
        address!("204faca1764b154221e35c0d20abb3c525710498"),
        address!("278d858f05b94576c1e6f73285886876ff6ef8d2"),
        address!("520ed467860d840ec6ca20f1dacb9c0fa5168aa7"),
        address!("00000000000225448ac7aec97c78cdbf0275752e"),
        address!("f30df313cfdef669e36110d3580a23cc4ac1def0"),
        address!("e434b49f62f74870c0ad49e12bfa2fa0c0df245d"),
        address!("e8852602f84e04e284286d8db01a41edd0ccefb0"),
        address!("b300000b72deaeb607a12d5f54773d1c19c7028d"),
    ]
    .into_iter()
    .collect();
    // Chainlink/Chronicle OCR2 transmit(...) selector verified on live Chain 4663 NVDA oracle pushes
    const OCR2_TRANSMIT_SEL: [u8; 4] = [0x6f, 0xad, 0xcf, 0x72];

    // Channel for strategy opportunities -> executor/shadow handler
    let (opp_tx, mut opp_rx) = mpsc::channel::<Opportunity>(256);

    // Spawn Opportunity Execution / Shadow Recorder task
    {
        let cfg_e = cfg.clone();
        let pol_e = Arc::clone(&policy);
        let sub_e = Arc::clone(&submitter);
        let pool_e = Arc::clone(&nonce_pool);
        let met_e = Arc::clone(&metrics);
        let rec_e = Arc::clone(&recorder);
        tokio::spawn(async move {
            while let Some(opp) = opp_rx.recv().await {
                match pol_e.price_and_check_ev(
                    opp.est_gas_units(),
                    opp.est_gross_profit_usd(),
                    &cfg_e.risk,
                ) {
                    Ok(bid) => {
                        let rec_outcome = rec_e.record(&opp, &met_e);
                        if shadow_mode {
                            match rec_outcome {
                                RecordOutcome::NewUnique => {
                                    info!(
                                        opp = %opp.label(),
                                        gross_usd = format!("{:.4}", opp.est_gross_profit_usd()),
                                        net_usd = format!("{:.4}", opp.est_net_profit_usd()),
                                        gas_usd = format!("{:.5}", bid.est_gas_cost_usd),
                                        guarded_slots = opp.guarded_slots().len(),
                                        "[SHADOW VERIFIED NEW] Opportunity recorded"
                                    );
                                }
                                RecordOutcome::Persisted { sightings, survival_ms } => {
                                    if sightings == 2 || sightings == 5 || sightings % 10 == 0 {
                                        info!(
                                            opp = %opp.label(),
                                            sightings,
                                            survival_ms,
                                            net_usd = format!("{:.4}", opp.est_net_profit_usd()),
                                            "[SHADOW PERSISTED] Opportunity still open on-chain"
                                        );
                                    }
                                }
                            }
                        } else if matches!(rec_outcome, RecordOutcome::NewUnique) {
                            if let Some(mut lease) = pool_e.try_acquire() {
                                match sub_e
                                    .submit_conditional(
                                        &mut lease,
                                        cfg_e.contracts.executor,
                                        opp.calldata().clone(),
                                        opp.est_gas_units().saturating_mul(13) / 10,
                                        bid,
                                        opp.guarded_slots(),
                                        cfg_e.risk.conditional_valid_secs,
                                    )
                                    .await
                                {
                                    Ok(SubmitOutcome::Accepted { tx_hash, rtt_ms }) => {
                                        info!(%tx_hash, rtt_ms, opp = %opp.label(), "LIVE TX ACCEPTED");
                                    }
                                    Ok(SubmitOutcome::ConditionFailedZeroGas { rtt_ms }) => {
                                        info!(rtt_ms, opp = %opp.label(), "LIVE TX GUARDED (-32003, 0 gas)");
                                    }
                                    Ok(SubmitOutcome::CircuitBroken { reason }) => {
                                        error!(%reason, "LIVE SUBMISSION CIRCUIT BREAKER TRIPPED");
                                    }
                                    Err(e) => warn!(err = %e, "Live submission error"),
                                }
                            } else {
                                warn!(opp = %opp.label(), "All hot EOA wallets busy; skipped");
                            }
                        }
                    }
                    Err(reason) => {
                        warn!(opp = %opp.label(), %reason, "Opportunity blocked by risk/EV breaker");
                    }
                }
            }
        });
    }

    // Coordinated scan timestamps so reactive triggers & periodic fallbacks NEVER collide and trigger public RPC 429s
    let last_morpho_scan_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let last_v4_scan_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // Spawn periodic Morpho Liquidation scanner (fallback only if no recent reactive scan)
    {
        let ms = Arc::clone(&morpho_strat);
        let db_m = db.clone();
        let wl_m = whitelist.clone();
        let pol_m = Arc::clone(&policy);
        let met_m = Arc::clone(&metrics);
        let tx_m = opp_tx.clone();
        let last_m = Arc::clone(&last_morpho_scan_ms);
        let poll_secs = cfg.risk.morpho_poll_interval_secs.max(15);
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(poll_secs));
            loop {
                iv.tick().await;
                let now = now_ms();
                if now.saturating_sub(last_m.load(Ordering::Relaxed)) < (poll_secs * 800) {
                    continue;
                }
                last_m.store(now, Ordering::Relaxed);
                let l2_blk = met_m.latest_feed_seq.load(Ordering::Relaxed);
                let fee_snap = pol_m.snapshot(now);
                match ms
                    .scan(&db_m, &wl_m, l2_blk, fee_snap.base_fee_wei, "periodic_morpho")
                    .await
                {
                    Ok(rep) => {
                        met_m.morpho_scans_total.fetch_add(1, Ordering::Relaxed);
                        if rep.revm_sims_run > 0 {
                            met_m.revm_sims_total.fetch_add(rep.revm_sims_run, Ordering::Relaxed);
                            met_m.revm_sim_total_us.fetch_add(rep.revm_total_us, Ordering::Relaxed);
                        }
                        if rep.rpc_verified_count > 0 {
                            met_m.rpc_verified_total.fetch_add(rep.rpc_verified_count, Ordering::Relaxed);
                        }
                        if rep.rpc_rejected_count > 0 {
                            met_m.rpc_rejected_total.fetch_add(rep.rpc_rejected_count, Ordering::Relaxed);
                        }
                        {
                            let mut g = met_m.inner.lock();
                            g.top_risky_positions = rep
                                .risky_positions
                                .iter()
                                .take(12)
                                .map(|p| rh_executor::shadow::MorphoWatchEntry {
                                    market_label: p.market_label.clone(),
                                    borrower: format!("{:#x}", p.borrower),
                                    health_factor: p.health_factor,
                                    debt_usd: p.debt_usd,
                                    lltv_pct: p.lltv_pct,
                                    predicted_liq_in_hours: p.predicted_liq_in_hours,
                                })
                                .collect();
                        }
                        for opp in rep.opportunities {
                            let _ = tx_m.send(opp).await;
                        }
                    }
                    Err(e) => warn!(err = %e, "Morpho scan error"),
                }
            }
        });
    }

    // Spawn periodic Uniswap V4 Triangular Arb scanner (fallback only if no recent reactive scan)
    {
        let vs = Arc::clone(&v4_strat);
        let db_v = db.clone();
        let pol_v = Arc::clone(&policy);
        let met_v = Arc::clone(&metrics);
        let tx_v = opp_tx.clone();
        let last_v = Arc::clone(&last_v4_scan_ms);
        let poll_ms = cfg.risk.v4_scan_interval_ms.max(4000);
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(poll_ms));
            loop {
                iv.tick().await;
                let now = now_ms();
                if now.saturating_sub(last_v.load(Ordering::Relaxed)) < (poll_ms * 8 / 10) {
                    continue;
                }
                last_v.store(now, Ordering::Relaxed);
                let l2_blk = met_v.latest_feed_seq.load(Ordering::Relaxed);
                let fee_snap = pol_v.snapshot(now);
                match vs
                    .scan(&db_v, l2_blk, fee_snap.base_fee_wei, "periodic_v4")
                    .await
                {
                    Ok(rep) => {
                        met_v.v4_scans_total.fetch_add(1, Ordering::Relaxed);
                        if rep.revm_sims_run > 0 {
                            met_v.revm_sims_total.fetch_add(rep.revm_sims_run, Ordering::Relaxed);
                            met_v.revm_sim_total_us.fetch_add(rep.revm_total_us, Ordering::Relaxed);
                        }
                        if rep.rpc_verified_count > 0 {
                            met_v.rpc_verified_total.fetch_add(rep.rpc_verified_count, Ordering::Relaxed);
                        }
                        if rep.rpc_rejected_count > 0 {
                            met_v.rpc_rejected_total.fetch_add(rep.rpc_rejected_count, Ordering::Relaxed);
                        }
                        for opp in rep.opportunities {
                            let _ = tx_v.send(opp).await;
                        }
                    }
                    Err(e) => warn!(err = %e, "V4 arb scan error"),
                }
            }
        });
    }

    // Spawn 30-second heartbeat summary logger
    {
        let met_h = Arc::clone(&metrics);
        let db_h = db.clone();
        let v4_cycles = v4_strat.cycle_count();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(30));
            loop {
                iv.tick().await;
                let s = met_h.summary();
                let lowest = s
                    .top_risky_positions
                    .first()
                    .map(|p| {
                        format!(
                            "{} HF={:.6} debt=${:.0} T_liq={:.1}h",
                            p.market_label,
                            p.health_factor,
                            p.debt_usd,
                            p.predicted_liq_in_hours.unwrap_or(-1.0)
                        )
                    })
                    .unwrap_or_else(|| "none".to_string());
                info!(
                    uptime_s = s.uptime_secs,
                    seq = s.latest_feed_seq,
                    frames = s.feed_frames_total,
                    txs = s.feed_txs_decoded_total,
                    mode = %s.ordering_mode,
                    base_fee_gwei = format!("{:.4}", s.base_fee_gwei),
                    v4_cycles,
                    revm_sims = s.revm_sims_total,
                    rpc_ok = s.rpc_verified_total,
                    rpc_rej = s.rpc_rejected_total,
                    cache_hit = format!("{:.1}%", db_h.cache_hit_rate() * 100.0),
                    opps = s.opportunities_detected,
                    dups = s.duplicate_sightings_suppressed,
                    max_surv_ms = s.max_opp_survival_ms,
                    lowest_morpho = %lowest,
                    "HEARTBEAT"
                );
            }
        });
    }

    // Main Sequencer Feed Reactive Loop (rate-limit-aware reactive triggers on Morpho/Oracle/V4 hits)
    let mut last_morpho_trigger = Instant::now() - Duration::from_secs(10);
    let mut last_v4_trigger = Instant::now() - Duration::from_secs(10);

    while let Some(ev) = feed_rx.recv().await {
        metrics.latest_feed_seq.store(ev.sequence_number, Ordering::Relaxed);
        if ev.l1_block_number > 0 {
            metrics.latest_l1_block.store(ev.l1_block_number, Ordering::Relaxed);
        }
        if ev.l2_timestamp > 0 {
            metrics.latest_l2_ts.store(ev.l2_timestamp, Ordering::Relaxed);
        }
        metrics.feed_frames_total.fetch_add(1, Ordering::Relaxed);
        metrics
            .feed_txs_decoded_total
            .fetch_add(ev.txs.len() as u64, Ordering::Relaxed);
        if ev.source == "primary" {
            metrics.feed_primary_wins.fetch_add(1, Ordering::Relaxed);
        } else {
            metrics.feed_delayed_wins.fetch_add(1, Ordering::Relaxed);
        }

        let mut hit_morpho_or_oracle = false;
        let mut hit_v4 = false;

        for tx in &ev.txs {
            if tx.selector == Some(OCR2_TRANSMIT_SEL) {
                hit_morpho_or_oracle = true;
            }
            if let Some(to) = tx.to {
                if to == morpho_addr || to == steakhouse_addr || watched_oracles.contains(&to) {
                    hit_morpho_or_oracle = true;
                }
                if watched_v4_routers.contains(&to) {
                    hit_v4 = true;
                }
            }
        }

        // Reactive Morpho backrun trigger (debounced 15s for public RPC safety; 0ms once on local Nitro)
        if hit_morpho_or_oracle && last_morpho_trigger.elapsed() >= Duration::from_secs(15) {
            last_morpho_trigger = Instant::now();
            last_morpho_scan_ms.store(now_ms(), Ordering::Relaxed);
            let ms = Arc::clone(&morpho_strat);
            let db_c = db.clone();
            let wl_c = whitelist.clone();
            let fee_wei = policy.snapshot(now_ms()).base_fee_wei;
            let seq = ev.sequence_number;
            let tx_c = opp_tx.clone();
            let met_c = Arc::clone(&metrics);
            tokio::spawn(async move {
                if let Ok(rep) = ms.scan(&db_c, &wl_c, seq, fee_wei, "feed_morpho_trigger").await {
                    met_c.morpho_scans_total.fetch_add(1, Ordering::Relaxed);
                    if rep.revm_sims_run > 0 {
                        met_c.revm_sims_total.fetch_add(rep.revm_sims_run, Ordering::Relaxed);
                        met_c.revm_sim_total_us.fetch_add(rep.revm_total_us, Ordering::Relaxed);
                    }
                    if rep.rpc_verified_count > 0 {
                        met_c.rpc_verified_total.fetch_add(rep.rpc_verified_count, Ordering::Relaxed);
                    }
                    if rep.rpc_rejected_count > 0 {
                        met_c.rpc_rejected_total.fetch_add(rep.rpc_rejected_count, Ordering::Relaxed);
                    }
                    {
                        let mut g = met_c.inner.lock();
                        g.top_risky_positions = rep
                            .risky_positions
                            .iter()
                            .take(12)
                            .map(|p| rh_executor::shadow::MorphoWatchEntry {
                                market_label: p.market_label.clone(),
                                borrower: format!("{:#x}", p.borrower),
                                health_factor: p.health_factor,
                                debt_usd: p.debt_usd,
                                lltv_pct: p.lltv_pct,
                                predicted_liq_in_hours: p.predicted_liq_in_hours,
                            })
                            .collect();
                    }
                    for opp in rep.opportunities {
                        let _ = tx_c.send(opp).await;
                    }
                }
            });
        }

        // Reactive V4 backrun trigger (debounced 4s for public RPC safety; 0ms once on local Nitro)
        if hit_v4 && last_v4_trigger.elapsed() >= Duration::from_secs(4) {
            last_v4_trigger = Instant::now();
            last_v4_scan_ms.store(now_ms(), Ordering::Relaxed);
            let vs = Arc::clone(&v4_strat);
            let db_c = db.clone();
            let fee_wei = policy.snapshot(now_ms()).base_fee_wei;
            let seq = ev.sequence_number;
            let tx_c = opp_tx.clone();
            let met_c = Arc::clone(&metrics);
            tokio::spawn(async move {
                if let Ok(rep) = vs.scan(&db_c, seq, fee_wei, "feed_v4_trigger").await {
                    met_c.v4_scans_total.fetch_add(1, Ordering::Relaxed);
                    if rep.revm_sims_run > 0 {
                        met_c.revm_sims_total.fetch_add(rep.revm_sims_run, Ordering::Relaxed);
                        met_c.revm_sim_total_us.fetch_add(rep.revm_total_us, Ordering::Relaxed);
                    }
                    if rep.rpc_verified_count > 0 {
                        met_c.rpc_verified_total.fetch_add(rep.rpc_verified_count, Ordering::Relaxed);
                    }
                    if rep.rpc_rejected_count > 0 {
                        met_c.rpc_rejected_total.fetch_add(rep.rpc_rejected_count, Ordering::Relaxed);
                    }
                    for opp in rep.opportunities {
                        let _ = tx_c.send(opp).await;
                    }
                }
            });
        }
    }

    Ok(())
}

async fn status_handler(State(metrics): State<Arc<ShadowMetrics>>) -> Json<ShadowSummary> {
    Json(metrics.summary())
}

async fn refresh_fees(rpc: &RpcClient, policy: &OrderingPolicy, metrics: &ShadowMetrics) {
    let base_fee = match rpc.eth_gas_price().await {
        Ok(v) => v,
        Err(e) => {
            warn!(err = %e, "eth_gasPrice poll failed");
            return;
        }
    };
    let tip = rpc.eth_max_priority_fee().await.unwrap_or(0);
    // ArbGasInfo(0x6c).getL1BaseFeeEstimate() -> 0xf5d6ded7
    let l1_est = match rpc.eth_call(ARB_GAS_INFO, &[0xf5, 0xd6, 0xde, 0xd7]).await {
        Ok(b) if b.len() >= 32 => U256::from_be_slice(&b[..32]).to::<u128>(),
        _ => 0,
    };

    let prev = policy.current_mode();
    let mode = policy.update_fees(base_fee, tip, l1_est);
    if mode != prev {
        warn!(?prev, ?mode, tip_wei = tip, "ORDERING MODE HOT-SWITCHED!");
    }
    let mut g = metrics.inner.lock();
    g.base_fee_gwei = (base_fee as f64) / 1e9;
    g.ordering_mode = format!("{mode:?}");
}

fn load_foundry_deployed_bytecode(path: &PathBuf) -> Option<Bytes> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let hex_s = val
        .get("deployedBytecode")
        .and_then(|v| v.get("object"))
        .and_then(|v| v.as_str())?;
    let bytes = hex::decode(hex_s.trim_start_matches("0x")).ok()?;
    if bytes.is_empty() {
        None
    } else {
        Some(Bytes::from(bytes))
    }
}

fn mapping_slot_address(key: Address, base_slot: u64) -> U256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(key.as_slice());
    buf[32..64].copy_from_slice(&U256::from(base_slot).to_be_bytes::<32>());
    U256::from_be_bytes(alloy::primitives::keccak256(buf).0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
