use crate::constants::{MORPHO_MARKET_SLOT, MORPHO_POSITION_SLOT, UNI_V4_POOLS_SLOT};
use alloy::primitives::{Address, B256, U256, keccak256};

/// Compute Uniswap V4 `PoolManager` slot0 storage key for a given `PoolId`.
/// Empirically verified on Robinhood Chain (4663): `keccak256(abi.encode(poolId, uint256(6)))`.
pub fn v4_pool_slot0(pool_id: B256) -> B256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(pool_id.as_slice());
    buf[32..64].copy_from_slice(&U256::from(UNI_V4_POOLS_SLOT).to_be_bytes::<32>());
    keccak256(buf)
}

/// Compute Uniswap V4 `PoolManager` liquidity storage key (`slot0 + 3`).
/// In v4-core `Pool.State`: slot0 (+0), feeGrowthGlobal0 (+1), feeGrowthGlobal1 (+2), liquidity (+3).
pub fn v4_pool_liquidity_slot(pool_id: B256) -> B256 {
    let base = U256::from_be_bytes(v4_pool_slot0(pool_id).0);
    B256::from((base + U256::from(3u64)).to_be_bytes::<32>())
}

/// Compute Morpho Blue `position[marketId][user]` base storage slot (`supplyShares` at +0).
/// Empirically verified on Robinhood Chain (4663):
///   `outer = keccak256(abi.encode(marketId, POSITION_SLOT=2))`
///   `slot0 = keccak256(abi.encode(user, outer))`
pub fn morpho_position_base_slot(market_id: B256, borrower: Address) -> B256 {
    let mut outer_buf = [0u8; 64];
    outer_buf[..32].copy_from_slice(market_id.as_slice());
    outer_buf[32..64].copy_from_slice(&U256::from(MORPHO_POSITION_SLOT).to_be_bytes::<32>());
    let outer = keccak256(outer_buf);

    let mut inner_buf = [0u8; 64];
    inner_buf[12..32].copy_from_slice(borrower.as_slice());
    inner_buf[32..64].copy_from_slice(outer.as_slice());
    keccak256(inner_buf)
}

/// Compute Morpho Blue packed `(uint128 borrowShares, uint128 collateral)` slot (`base + 1`).
/// Binding this single 32-byte slot in `eth_sendRawTransactionConditional` guarantees
/// zero-gas `-32003` rejection if any competing liquidator hits the position first!
pub fn morpho_position_borrow_collateral_slot(market_id: B256, borrower: Address) -> B256 {
    let base = U256::from_be_bytes(morpho_position_base_slot(market_id, borrower).0);
    B256::from((base + U256::from(1u64)).to_be_bytes::<32>())
}

/// Compute Morpho Blue `market[marketId]` base slot (`MARKET_SLOT = 3`).
pub fn morpho_market_base_slot(market_id: B256) -> B256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(market_id.as_slice());
    buf[32..64].copy_from_slice(&U256::from(MORPHO_MARKET_SLOT).to_be_bytes::<32>());
    keccak256(buf)
}

/// Pack `(borrow_shares: u128, collateral: u128)` into Morpho's exact storage word layout
/// (low 128 bits = borrowShares, high 128 bits = collateral).
pub fn pack_morpho_borrow_collateral(borrow_shares: u128, collateral: u128) -> B256 {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(&collateral.to_be_bytes());
    bytes[16..32].copy_from_slice(&borrow_shares.to_be_bytes());
    B256::from(bytes)
}

/// Unpack Morpho's storage word at `position_slot + 1` into `(borrow_shares, collateral)`.
pub fn unpack_morpho_borrow_collateral(word: B256) -> (u128, u128) {
    let collateral = u128::from_be_bytes(word.0[0..16].try_into().unwrap());
    let borrow_shares = u128::from_be_bytes(word.0[16..32].try_into().unwrap());
    (borrow_shares, collateral)
}

/// Unpack Uniswap V4 `slot0` word into `(sqrt_price_x96, tick, protocol_fee, lp_fee)`.
pub fn unpack_v4_slot0(word: B256) -> (U256, i32, u32, u32) {
    let val = U256::from_be_bytes(word.0);
    let mask_160 = (U256::from(1u64) << 160) - U256::from(1u64);
    let mask_24 = U256::from(0xFF_FFFFu64);
    let sqrt_price_x96 = val & mask_160;
    let tick_raw = ((val >> 160usize) & mask_24).to::<u32>();
    // Sign-extend 24-bit int24
    let tick = if tick_raw & 0x80_0000 != 0 {
        (tick_raw | 0xFF00_0000) as i32
    } else {
        tick_raw as i32
    };
    let protocol_fee = ((val >> 184usize) & mask_24).to::<u32>();
    let lp_fee = ((val >> 208usize) & mask_24).to::<u32>();
    (sqrt_price_x96, tick, protocol_fee, lp_fee)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, b256};

    #[test]
    fn test_morpho_slot_pack_roundtrip() {
        let bs = 123_456_789_012_345u128;
        let col = 999_888_777_666_555_444u128;
        let packed = pack_morpho_borrow_collateral(bs, col);
        assert_eq!(unpack_morpho_borrow_collateral(packed), (bs, col));
    }

    #[test]
    fn test_verified_mainnet_slots() {
        // Verified against live Robinhood Chain (4663) eth_getStorageAt in Phase 0:
        // spUSDG/USDG marketId + whale borrower -> slot prefix 0x9a764573e846..
        let mkt = b256!("0309c02dabf0be02682af1a2bde9a457f4df0f0b6bc889cde3f948e5315e4114");
        let user = address!("39f434f2beaba6df1f200350813c19f5d6d0bebc");
        let slot = morpho_position_borrow_collateral_slot(mkt, user);
        assert!(format!("{slot:#x}").starts_with("0x9a764573e846"));

        // ETH/USDG V4 pool -> slot prefix 0xa652248898f7..
        let pid = b256!("a791e5169faf703c0b63fd9552c33ec1128a773a00f5dc33a640da62a022cd35");
        let v4slot = v4_pool_slot0(pid);
        assert!(format!("{v4slot:#x}").starts_with("0xa652248898f7"));
    }
}
