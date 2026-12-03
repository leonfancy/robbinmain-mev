use alloy::network::EthereumWallet;
use alloy::primitives::Address;
use alloy::signers::local::PrivateKeySigner;
use anyhow::Context;
use parking_lot::Mutex;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

struct EoaSlot {
    address: Address,
    wallet: EthereumWallet,
    next_nonce: AtomicU64,
    in_flight: Mutex<bool>,
}

/// Lease on an idle EOA wallet + nonce; returns to pool automatically on drop.
pub struct EoaLease {
    pool: Arc<MultiEoaNoncePool>,
    idx: usize,
    pub address: Address,
    pub nonce: u64,
    committed: bool,
}

impl EoaLease {
    pub fn wallet(&self) -> &EthereumWallet {
        &self.pool.slots[self.idx].wallet
    }

    /// Mark nonce consumed (transaction was accepted by Sequencer).
    pub fn commit_nonce(&mut self) {
        if !self.committed {
            self.pool.slots[self.idx]
                .next_nonce
                .fetch_add(1, Ordering::AcqRel);
            self.committed = true;
        }
    }

    /// Force-resync nonce from chain after error/drop.
    pub fn override_nonce(&self, onchain_nonce: u64) {
        self.pool.slots[self.idx]
            .next_nonce
            .store(onchain_nonce, Ordering::Release);
    }
}

impl Drop for EoaLease {
    fn drop(&mut self) {
        *self.pool.slots[self.idx].in_flight.lock() = false;
    }
}

/// Multi-EOA hot wallet pool preventing head-of-line nonce blocking during 100ms bursts
/// and Arbitrum PGA nonce-cache stalls.
pub struct MultiEoaNoncePool {
    slots: Vec<EoaSlot>,
    cursor: AtomicUsize,
}

impl MultiEoaNoncePool {
    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            slots: Vec::new(),
            cursor: AtomicUsize::new(0),
        })
    }

    /// Load comma-separated hex private keys from env var (e.g. `RH_HOT_KEYS`).
    pub fn from_hex_keys(keys: &[String]) -> anyhow::Result<Arc<Self>> {
        let mut slots = Vec::with_capacity(keys.len());
        for (i, raw) in keys.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let signer = PrivateKeySigner::from_str(trimmed)
                .with_context(|| format!("invalid hex private key at index {i}"))?;
            let address = signer.address();
            let wallet = EthereumWallet::from(signer);
            slots.push(EoaSlot {
                address,
                wallet,
                next_nonce: AtomicU64::new(0),
                in_flight: Mutex::new(false),
            });
        }
        Ok(Arc::new(Self {
            slots,
            cursor: AtomicUsize::new(0),
        }))
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn addresses(&self) -> Vec<Address> {
        self.slots.iter().map(|s| s.address).collect()
    }

    pub fn set_initial_nonce(&self, addr: Address, nonce: u64) {
        for s in &self.slots {
            if s.address == addr {
                s.next_nonce.store(nonce, Ordering::Release);
            }
        }
    }

    /// Round-robin acquire an idle EOA wallet lease.
    pub fn try_acquire(self: &Arc<Self>) -> Option<EoaLease> {
        let n = self.slots.len();
        if n == 0 {
            return None;
        }
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % n;
        for offset in 0..n {
            let idx = (start + offset) % n;
            let mut busy = self.slots[idx].in_flight.lock();
            if !*busy {
                *busy = true;
                let nonce = self.slots[idx].next_nonce.load(Ordering::Acquire);
                return Some(EoaLease {
                    pool: Arc::clone(self),
                    idx,
                    address: self.slots[idx].address,
                    nonce,
                    committed: false,
                });
            }
        }
        None
    }
}
