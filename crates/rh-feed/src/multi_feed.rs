use crate::decoder::{FeedFrameEvent, decode_broadcast_message};
use crate::ws_deflate::DeflateWsClient;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Spawn dual redundant Sequencer Feed consumers (primary + delayed failover)
/// with lock-free First-to-Arrive sequence number deduplication.
pub fn spawn_dual_feed(
    primary_url: String,
    delayed_url: Option<String>,
    chain_id: u64,
    tx: mpsc::Sender<FeedFrameEvent>,
) {
    let highest_seq = Arc::new(AtomicU64::new(0));

    spawn_one_feed(
        "primary",
        primary_url,
        chain_id,
        tx.clone(),
        Arc::clone(&highest_seq),
    );

    if let Some(d_url) = delayed_url {
        if !d_url.is_empty() {
            spawn_one_feed("delayed", d_url, chain_id, tx, highest_seq);
        }
    }
}

fn spawn_one_feed(
    source: &'static str,
    url: String,
    chain_id: u64,
    tx: mpsc::Sender<FeedFrameEvent>,
    highest_seq: Arc<AtomicU64>,
) {
    tokio::spawn(async move {
        let mut backoff_ms = 250u64;
        loop {
            match DeflateWsClient::connect(&url, chain_id).await {
                Ok(mut ws) => {
                    info!(source, %url, "Sequencer Feed connected (permessage-deflate active)");
                    backoff_ms = 250;
                    loop {
                        match ws.next_message().await {
                            Ok(payload) => {
                                let now_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as u64;
                                match decode_broadcast_message(&payload, source, now_ms) {
                                    Ok(events) => {
                                        for ev in events {
                                            // Atomic First-to-Arrive dedup by sequence_number
                                            let prev = highest_seq
                                                .fetch_max(ev.sequence_number, Ordering::AcqRel);
                                            if ev.sequence_number > prev {
                                                if tx.send(ev).await.is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        warn!(source, err = %e, "Failed to decode BroadcastMessage");
                                    }
                                }
                            }
                            Err(e) => {
                                warn!(source, err = %e, "Sequencer Feed disconnected; reconnecting");
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!(source, %url, err = %e, backoff_ms, "Sequencer Feed connect error");
                }
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(5_000);
        }
    });
}
