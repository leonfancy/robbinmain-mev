use chrono::Utc;
use parking_lot::Mutex;
use rh_common::Opportunity;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MorphoWatchEntry {
    pub market_label: String,
    pub borrower: String,
    pub health_factor: f64,
    pub debt_usd: f64,
    pub lltv_pct: f64,
    pub predicted_liq_in_hours: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowSummary {
    pub uptime_secs: u64,
    pub shadow_mode: bool,
    pub latest_feed_seq: u64,
    pub latest_l1_block: u64,
    pub latest_l2_ts: u64,
    pub feed_frames_total: u64,
    pub feed_txs_decoded_total: u64,
    pub feed_primary_wins: u64,
    pub feed_delayed_wins: u64,
    pub morpho_scans_total: u64,
    pub v4_scans_total: u64,
    pub revm_sims_total: u64,
    pub revm_sim_avg_us: f64,
    pub opportunities_detected: u64,
    pub morpho_opps_detected: u64,
    pub v4_opps_detected: u64,
    pub total_est_net_profit_usd: f64,
    pub base_fee_gwei: f64,
    pub ordering_mode: String,
    pub whitelist_stock_count: usize,
    pub pending_erc8056_actions: usize,
    pub top_risky_positions: Vec<MorphoWatchEntry>,
    pub recent_opportunities: Vec<String>,
}

pub struct ShadowMetrics {
    pub started_at: std::time::Instant,
    pub shadow_mode: bool,
    pub latest_feed_seq: AtomicU64,
    pub latest_l1_block: AtomicU64,
    pub latest_l2_ts: AtomicU64,
    pub feed_frames_total: AtomicU64,
    pub feed_txs_decoded_total: AtomicU64,
    pub feed_primary_wins: AtomicU64,
    pub feed_delayed_wins: AtomicU64,
    pub morpho_scans_total: AtomicU64,
    pub v4_scans_total: AtomicU64,
    pub revm_sims_total: AtomicU64,
    pub revm_sim_total_us: AtomicU64,
    pub opportunities_detected: AtomicU64,
    pub morpho_opps_detected: AtomicU64,
    pub v4_opps_detected: AtomicU64,
    pub inner: Mutex<MetricsInner>,
}

pub struct MetricsInner {
    pub total_est_net_profit_usd: f64,
    pub base_fee_gwei: f64,
    pub ordering_mode: String,
    pub whitelist_stock_count: usize,
    pub pending_erc8056_actions: usize,
    pub top_risky_positions: Vec<MorphoWatchEntry>,
    pub recent_opportunities: Vec<String>,
}

impl ShadowMetrics {
    pub fn new(shadow_mode: bool) -> Self {
        Self {
            started_at: std::time::Instant::now(),
            shadow_mode,
            latest_feed_seq: AtomicU64::new(0),
            latest_l1_block: AtomicU64::new(0),
            latest_l2_ts: AtomicU64::new(0),
            feed_frames_total: AtomicU64::new(0),
            feed_txs_decoded_total: AtomicU64::new(0),
            feed_primary_wins: AtomicU64::new(0),
            feed_delayed_wins: AtomicU64::new(0),
            morpho_scans_total: AtomicU64::new(0),
            v4_scans_total: AtomicU64::new(0),
            revm_sims_total: AtomicU64::new(0),
            revm_sim_total_us: AtomicU64::new(0),
            opportunities_detected: AtomicU64::new(0),
            morpho_opps_detected: AtomicU64::new(0),
            v4_opps_detected: AtomicU64::new(0),
            inner: Mutex::new(MetricsInner {
                total_est_net_profit_usd: 0.0,
                base_fee_gwei: 0.02,
                ordering_mode: "Fcfs".to_string(),
                whitelist_stock_count: 0,
                pending_erc8056_actions: 0,
                top_risky_positions: Vec::new(),
                recent_opportunities: Vec::new(),
            }),
        }
    }

    pub fn record_revm_sim(&self, elapsed_us: u64) {
        self.revm_sims_total.fetch_add(1, Ordering::Relaxed);
        self.revm_sim_total_us.fetch_add(elapsed_us, Ordering::Relaxed);
    }

    pub fn summary(&self) -> ShadowSummary {
        let g = self.inner.lock();
        let sims = self.revm_sims_total.load(Ordering::Relaxed);
        let sim_us = self.revm_sim_total_us.load(Ordering::Relaxed);
        ShadowSummary {
            uptime_secs: self.started_at.elapsed().as_secs(),
            shadow_mode: self.shadow_mode,
            latest_feed_seq: self.latest_feed_seq.load(Ordering::Relaxed),
            latest_l1_block: self.latest_l1_block.load(Ordering::Relaxed),
            latest_l2_ts: self.latest_l2_ts.load(Ordering::Relaxed),
            feed_frames_total: self.feed_frames_total.load(Ordering::Relaxed),
            feed_txs_decoded_total: self.feed_txs_decoded_total.load(Ordering::Relaxed),
            feed_primary_wins: self.feed_primary_wins.load(Ordering::Relaxed),
            feed_delayed_wins: self.feed_delayed_wins.load(Ordering::Relaxed),
            morpho_scans_total: self.morpho_scans_total.load(Ordering::Relaxed),
            v4_scans_total: self.v4_scans_total.load(Ordering::Relaxed),
            revm_sims_total: sims,
            revm_sim_avg_us: if sims > 0 { sim_us as f64 / sims as f64 } else { 0.0 },
            opportunities_detected: self.opportunities_detected.load(Ordering::Relaxed),
            morpho_opps_detected: self.morpho_opps_detected.load(Ordering::Relaxed),
            v4_opps_detected: self.v4_opps_detected.load(Ordering::Relaxed),
            total_est_net_profit_usd: g.total_est_net_profit_usd,
            base_fee_gwei: g.base_fee_gwei,
            ordering_mode: g.ordering_mode.clone(),
            whitelist_stock_count: g.whitelist_stock_count,
            pending_erc8056_actions: g.pending_erc8056_actions,
            top_risky_positions: g.top_risky_positions.clone(),
            recent_opportunities: g.recent_opportunities.clone(),
        }
    }
}

pub struct ShadowRecorder {
    file: Mutex<File>,
    pub path: PathBuf,
}

impl ShadowRecorder {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(p)?;
        Ok(Self {
            file: Mutex::new(file),
            path: p.to_path_buf(),
        })
    }

    pub fn record(&self, opp: &Opportunity, metrics: &ShadowMetrics) {
        metrics.opportunities_detected.fetch_add(1, Ordering::Relaxed);
        match opp {
            Opportunity::MorphoLiquidation { .. } => {
                metrics.morpho_opps_detected.fetch_add(1, Ordering::Relaxed);
            }
            Opportunity::V4TriangularArb { .. } => {
                metrics.v4_opps_detected.fetch_add(1, Ordering::Relaxed);
            }
        }
        {
            let mut g = metrics.inner.lock();
            g.total_est_net_profit_usd += opp.est_net_profit_usd();
            let line = format!(
                "{} | {} | gross=${:.4} net=${:.4} gas={}",
                Utc::now().format("%H:%M:%S"),
                opp.label(),
                opp.est_gross_profit_usd(),
                opp.est_net_profit_usd(),
                opp.est_gas_units()
            );
            g.recent_opportunities.push(line);
            if g.recent_opportunities.len() > 25 {
                g.recent_opportunities.remove(0);
            }
        }

        let record = serde_json::json!({
            "recorded_at_utc": Utc::now().to_rfc3339(),
            "opportunity": opp,
        });
        if let Ok(line) = serde_json::to_string(&record) {
            let mut f = self.file.lock();
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}
