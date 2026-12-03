use chrono::Utc;
use parking_lot::Mutex;
use rh_common::{GuardedSlot, Opportunity};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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
    pub rpc_verified_total: u64,
    pub rpc_rejected_total: u64,
    pub opportunities_detected: u64,
    pub duplicate_sightings_suppressed: u64,
    pub morpho_opps_detected: u64,
    pub v4_opps_detected: u64,
    pub max_opp_survival_ms: u64,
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
    pub rpc_verified_total: AtomicU64,
    pub rpc_rejected_total: AtomicU64,
    pub opportunities_detected: AtomicU64,
    pub duplicate_sightings_suppressed: AtomicU64,
    pub morpho_opps_detected: AtomicU64,
    pub v4_opps_detected: AtomicU64,
    pub max_opp_survival_ms: AtomicU64,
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
            rpc_verified_total: AtomicU64::new(0),
            rpc_rejected_total: AtomicU64::new(0),
            opportunities_detected: AtomicU64::new(0),
            duplicate_sightings_suppressed: AtomicU64::new(0),
            morpho_opps_detected: AtomicU64::new(0),
            v4_opps_detected: AtomicU64::new(0),
            max_opp_survival_ms: AtomicU64::new(0),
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
            rpc_verified_total: self.rpc_verified_total.load(Ordering::Relaxed),
            rpc_rejected_total: self.rpc_rejected_total.load(Ordering::Relaxed),
            opportunities_detected: self.opportunities_detected.load(Ordering::Relaxed),
            duplicate_sightings_suppressed: self.duplicate_sightings_suppressed.load(Ordering::Relaxed),
            morpho_opps_detected: self.morpho_opps_detected.load(Ordering::Relaxed),
            v4_opps_detected: self.v4_opps_detected.load(Ordering::Relaxed),
            max_opp_survival_ms: self.max_opp_survival_ms.load(Ordering::Relaxed),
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OppDedupKey {
    label: String,
    guarded_slots: Vec<GuardedSlot>,
}

#[derive(Debug, Clone)]
struct ActiveSighting {
    first_seen_ms: u64,
    last_seen_ms: u64,
    sightings: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Brand-new unique on-chain state opportunity.
    NewUnique,
    /// Same `(label, guarded_slots)` state still alive across consecutive scans; returns `survival_ms`.
    Persisted { sightings: u64, survival_ms: u64 },
}

const DEDUP_STALE_MS: u64 = 120_000;

pub struct ShadowRecorder {
    file: Mutex<File>,
    active: Mutex<HashMap<OppDedupKey, ActiveSighting>>,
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
            active: Mutex::new(HashMap::new()),
            path: p.to_path_buf(),
        })
    }

    /// Record a verified opportunity with `(label, guarded_slots)` deduplication and survival-time tracking.
    /// Prevents double-counting identical on-chain states across scans while measuring real opportunity lifespan.
    pub fn record(&self, opp: &Opportunity, metrics: &ShadowMetrics) -> RecordOutcome {
        let now_ms = opp.detected_at_ms();
        let key = OppDedupKey {
            label: opp.label(),
            guarded_slots: opp.guarded_slots().to_vec(),
        };

        let outcome = {
            let mut map = self.active.lock();
            map.retain(|_, v| now_ms.saturating_sub(v.last_seen_ms) <= DEDUP_STALE_MS);

            if let Some(entry) = map.get_mut(&key) {
                entry.last_seen_ms = now_ms;
                entry.sightings += 1;
                let survival_ms = now_ms.saturating_sub(entry.first_seen_ms);
                RecordOutcome::Persisted {
                    sightings: entry.sightings,
                    survival_ms,
                }
            } else {
                map.insert(
                    key,
                    ActiveSighting {
                        first_seen_ms: now_ms,
                        last_seen_ms: now_ms,
                        sightings: 1,
                    },
                );
                RecordOutcome::NewUnique
            }
        };

        match outcome {
            RecordOutcome::NewUnique => {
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
                    "event": "new",
                    "recorded_at_utc": Utc::now().to_rfc3339(),
                    "opportunity": opp,
                });
                if let Ok(line) = serde_json::to_string(&record) {
                    let mut f = self.file.lock();
                    let _ = writeln!(f, "{line}");
                    let _ = f.flush();
                }
            }
            RecordOutcome::Persisted { sightings, survival_ms } => {
                metrics
                    .duplicate_sightings_suppressed
                    .fetch_add(1, Ordering::Relaxed);
                metrics
                    .max_opp_survival_ms
                    .fetch_max(survival_ms, Ordering::Relaxed);
                // Log persistence milestones (2nd, 5th, 10th, every 10th sighting) to measure real on-chain lifespan
                if sightings == 2 || sightings == 5 || sightings % 10 == 0 {
                    let record = serde_json::json!({
                        "event": "persisted",
                        "recorded_at_utc": Utc::now().to_rfc3339(),
                        "label": opp.label(),
                        "sightings": sightings,
                        "survival_ms": survival_ms,
                        "est_net_profit_usd": opp.est_net_profit_usd(),
                    });
                    if let Ok(line) = serde_json::to_string(&record) {
                        let mut f = self.file.lock();
                        let _ = writeln!(f, "{line}");
                        let _ = f.flush();
                    }
                }
            }
        }

        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, B256, Bytes, U256};

    fn sample_v4_opp(slot_val: u64, ts_ms: u64) -> Opportunity {
        Opportunity::V4TriangularArb {
            path_label: "USDG->ETH | ETH->USDG".to_string(),
            hops: 2,
            amount_in: U256::from(1_000_000_000u64),
            profit_token: Address::ZERO,
            est_gross_profit_usd: 2.50,
            est_gas_units: 220_000,
            est_net_profit_usd: 2.49,
            calldata: Bytes::new(),
            guarded_slots: vec![GuardedSlot {
                account: Address::ZERO,
                slot: B256::from(U256::from(1u64).to_be_bytes::<32>()),
                expected_value: B256::from(U256::from(slot_val).to_be_bytes::<32>()),
            }],
            has_hooks: false,
            trigger_source: "test".to_string(),
            detected_at_ms: ts_ms,
        }
    }

    #[test]
    fn dedup_tracks_survival_without_double_counting() {
        let tmp = std::env::temp_dir().join(format!(
            "rh_shadow_dedup_test_{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        let rec = ShadowRecorder::open(&tmp).unwrap();
        let met = ShadowMetrics::new(true);

        let o1 = sample_v4_opp(100, 1_000);
        let o2 = sample_v4_opp(100, 6_000); // exact same slot0 -> persisted 5000ms
        let o3 = sample_v4_opp(200, 7_000); // changed slot0 -> brand new unique opp

        assert_eq!(rec.record(&o1, &met), RecordOutcome::NewUnique);
        assert_eq!(
            rec.record(&o2, &met),
            RecordOutcome::Persisted {
                sightings: 2,
                survival_ms: 5_000
            }
        );
        assert_eq!(rec.record(&o3, &met), RecordOutcome::NewUnique);

        let s = met.summary();
        assert_eq!(s.opportunities_detected, 2);
        assert_eq!(s.duplicate_sightings_suppressed, 1);
        assert_eq!(s.max_opp_survival_ms, 5_000);
        assert!((s.total_est_net_profit_usd - 4.98).abs() < 1e-6);

        let _ = std::fs::remove_file(&tmp);
    }
}
