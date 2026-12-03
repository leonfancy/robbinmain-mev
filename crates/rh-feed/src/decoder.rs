use alloy::consensus::{Transaction, TxEnvelope};
use alloy::eips::eip2718::Decodable2718;
use alloy::primitives::{Address, B256, Bytes, TxKind, keccak256};
use base64::Engine;
use serde::Deserialize;

/// Nitro L2 message kinds (`arbos/parse_l2.go`)
pub const L2_MSG_UNSIGNED_USER_TX: u8 = 0;
pub const L2_MSG_CONTRACT_TX: u8 = 1;
pub const L2_MSG_NONMUTATING_CALL: u8 = 2;
pub const L2_MSG_BATCH: u8 = 3;
pub const L2_MSG_SIGNED_TX: u8 = 4;
pub const L2_MSG_HEARTBEAT: u8 = 6;
pub const L2_MSG_SIGNED_COMPRESSED_TX: u8 = 7;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroadcastMessage {
    pub version: Option<i32>,
    #[serde(default)]
    pub messages: Vec<BroadcastFeedMessage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroadcastFeedMessage {
    pub sequence_number: u64,
    pub message: Option<MessageWithMetadata>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageWithMetadata {
    pub message: Option<L1IncomingMessage>,
    pub delayed_messages_read: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L1IncomingMessage {
    pub header: Option<L1IncomingMessageHeader>,
    #[serde(default)]
    pub l2_msg: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L1IncomingMessageHeader {
    pub kind: Option<u8>,
    pub sender: Option<String>,
    pub block_number: Option<u64>,
    pub timestamp: Option<u64>,
}

/// Decoded L2 transaction extracted straight from Nitro Sequencer Feed.
#[derive(Debug, Clone)]
pub struct DecodedFeedTx {
    pub tx_hash: B256,
    pub to: Option<Address>,
    pub selector: Option<[u8; 4]>,
    pub input: Bytes,
    pub gas_limit: u64,
}

/// Normalized event emitted per Nitro sequence number.
#[derive(Debug, Clone)]
pub struct FeedFrameEvent {
    pub source: &'static str,
    pub sequence_number: u64,
    pub l1_block_number: u64,
    pub l2_timestamp: u64,
    pub received_at_ms: u64,
    pub txs: Vec<DecodedFeedTx>,
}

/// Decode a raw Nitro `BroadcastMessage` JSON payload into normalized per-sequence events.
pub fn decode_broadcast_message(
    json_bytes: &[u8],
    source: &'static str,
    received_at_ms: u64,
) -> anyhow::Result<Vec<FeedFrameEvent>> {
    let bm: BroadcastMessage = serde_json::from_slice(json_bytes)?;
    let mut events = Vec::with_capacity(bm.messages.len());

    for item in bm.messages {
        let Some(meta) = item.message else { continue };
        let Some(inner) = meta.message else { continue };
        let hdr = inner.header.as_ref();
        let l1_block = hdr.and_then(|h| h.block_number).unwrap_or(0);
        let l2_ts = hdr.and_then(|h| h.timestamp).unwrap_or(0);

        let mut txs = Vec::new();
        if !inner.l2_msg.is_empty() {
            if let Ok(raw_l2) = base64::engine::general_purpose::STANDARD.decode(&inner.l2_msg) {
                parse_l2_msg_recursive(&raw_l2, 0, &mut txs);
            }
        }

        events.push(FeedFrameEvent {
            source,
            sequence_number: item.sequence_number,
            l1_block_number: l1_block,
            l2_timestamp: l2_ts,
            received_at_ms,
            txs,
        });
    }

    Ok(events)
}

fn parse_l2_msg_recursive(data: &[u8], depth: u8, out: &mut Vec<DecodedFeedTx>) {
    if data.is_empty() || depth > 4 {
        return;
    }
    match data[0] {
        L2_MSG_BATCH => {
            // Format: 0x03 followed by repeated [u64 big-endian length][nested l2Msg bytes]
            let mut offset = 1usize;
            while offset + 8 <= data.len() {
                let len = u64::from_be_bytes(data[offset..offset + 8].try_into().unwrap()) as usize;
                offset += 8;
                if len == 0 || offset + len > data.len() {
                    break;
                }
                parse_l2_msg_recursive(&data[offset..offset + len], depth + 1, out);
                offset += len;
            }
        }
        L2_MSG_SIGNED_TX => {
            let raw_tx = &data[1..];
            if raw_tx.is_empty() {
                return;
            }
            let mut slice = raw_tx;
            if let Ok(env) = TxEnvelope::decode_2718(&mut slice) {
                let tx_hash = keccak256(raw_tx);
                let to = match env.kind() {
                    TxKind::Call(addr) => Some(addr),
                    TxKind::Create => None,
                };
                let input = env.input().clone();
                let selector = if input.len() >= 4 {
                    Some([input[0], input[1], input[2], input[3]])
                } else {
                    None
                };
                out.push(DecodedFeedTx {
                    tx_hash,
                    to,
                    selector,
                    input,
                    gas_limit: env.gas_limit(),
                });
            }
        }
        L2_MSG_HEARTBEAT | L2_MSG_UNSIGNED_USER_TX | L2_MSG_CONTRACT_TX | L2_MSG_NONMUTATING_CALL
        | L2_MSG_SIGNED_COMPRESSED_TX => {}
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_live_mainnet_broadcast_frame_shape() {
        // Real Robinhood Chain (4663) BroadcastMessage envelope captured in Phase 0
        let sample = br#"{"version":1,"messages":[{"sequenceNumber":128778813,"message":{"message":{"header":{"kind":3,"sender":"0xa4b000000000000000000073657175656e636572","blockNumber":26547892,"timestamp":1796280213,"requestId":null,"baseFeeL1":0},"l2Msg":"Bg=="}}}]}"#;
        let evs = decode_broadcast_message(sample, "primary", 1000).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].sequence_number, 128_778_813);
        assert_eq!(evs[0].l1_block_number, 26_547_892);
        assert_eq!(evs[0].l2_timestamp, 1_796_280_213);
        assert!(evs[0].txs.is_empty()); // 0x06 = heartbeat
    }
}
