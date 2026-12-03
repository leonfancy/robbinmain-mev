use alloy::primitives::U256;

/// Morpho Blue math constants
pub const WAD: u128 = 1_000_000_000_000_000_000; // 1e18
pub const ORACLE_PRICE_SCALE: u128 = 1_000_000_000_000_000_000_000_000_000_000_000_000; // 1e36
pub const VIRTUAL_SHARES: u128 = 1_000_000; // 1e6
pub const VIRTUAL_ASSETS: u128 = 1;
pub const MAX_LIQUIDATION_INCENTIVE_FACTOR: f64 = 1.15;
pub const LIQUIDATION_CURSOR: f64 = 0.30;

/// Morpho Blue immutable Liquidation Incentive Factor (LIF):
/// `LIF = min(1.15, 1 / (1 - 0.3 * (1 - LLTV)))`
pub fn liquidation_incentive_factor(lltv_wad: u128) -> f64 {
    let lltv = (lltv_wad as f64) / (WAD as f64);
    let denom = 1.0 - LIQUIDATION_CURSOR * (1.0 - lltv);
    if denom <= 0.0 {
        return MAX_LIQUIDATION_INCENTIVE_FACTOR;
    }
    (1.0 / denom).min(MAX_LIQUIDATION_INCENTIVE_FACTOR)
}

/// Liquidation bonus percentage (e.g. 0.0262 for 91.5% LLTV, 0.1268 for 62.5% LLTV).
pub fn liquidation_bonus_pct(lltv_wad: u128) -> f64 {
    liquidation_incentive_factor(lltv_wad) - 1.0
}

/// Exact Morpho Blue `SharesMathLib.toAssetsUp(shares, totalAssets, totalShares)`.
pub fn to_assets_up(shares: u128, total_assets: u128, total_shares: u128) -> u128 {
    let num = U256::from(shares) * U256::from(total_assets + VIRTUAL_ASSETS);
    let den = U256::from(total_shares + VIRTUAL_SHARES);
    ((num + den - U256::from(1u64)) / den).to::<u128>()
}

/// Morpho Blue `MathLib.wTaylorCompounded(x, n)` — 3rd-order Taylor approximation of `exp(rate * dt) - 1`
/// used inside `Morpho._accrueInterest()`.
pub fn w_taylor_compounded(rate_per_sec_wad: u128, elapsed_secs: u64) -> u128 {
    if elapsed_secs == 0 || rate_per_sec_wad == 0 {
        return 0;
    }
    let wad = U256::from(WAD);
    let first = U256::from(rate_per_sec_wad) * U256::from(elapsed_secs);
    let second = (first * first) / (U256::from(2u64) * wad);
    let third = (second * first) / (U256::from(3u64) * wad);
    (first + second + third).to::<u128>()
}

/// Project `total_borrow_assets` forward by `elapsed_secs` at `borrow_rate_per_sec_wad`.
pub fn project_total_borrow_assets(
    total_borrow_assets: u128,
    borrow_rate_per_sec_wad: u128,
    elapsed_secs: u64,
) -> u128 {
    let comp = w_taylor_compounded(borrow_rate_per_sec_wad, elapsed_secs);
    let interest = (U256::from(total_borrow_assets) * U256::from(comp)) / U256::from(WAD);
    total_borrow_assets.saturating_add(interest.to::<u128>())
}

/// Compute Morpho Health Factor `HF = (collateral * oraclePrice / 1e36 * LLTV / 1e18) / borrowedAssets`.
pub fn compute_health_factor(
    collateral: u128,
    borrow_shares: u128,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
    oracle_price: U256,
    lltv_wad: u128,
) -> Option<f64> {
    if borrow_shares == 0 || oracle_price.is_zero() {
        return None;
    }
    let debt_assets = to_assets_up(borrow_shares, total_borrow_assets, total_borrow_shares);
    if debt_assets == 0 {
        return None;
    }
    let col_in_loan = (U256::from(collateral) * oracle_price) / U256::from(ORACLE_PRICE_SCALE);
    let max_borrow = (col_in_loan * U256::from(lltv_wad)) / U256::from(WAD);
    let max_f = max_borrow.to::<u128>() as f64;
    let debt_f = debt_assets as f64;
    Some(max_f / debt_f)
}

/// Solve exact critical Unix timestamp `T_liq` at which continuous interest accrual pushes a healthy
/// position (`HF >= 1.0`) strictly below `1.000000` (assuming static oracle price).
/// Uses exact Morpho `wTaylorCompounded` + binary search for second-level precision!
pub fn solve_accrue_liquidation_timestamp(
    collateral: u128,
    borrow_shares: u128,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
    last_update_ts: u64,
    borrow_rate_per_sec_wad: u128,
    oracle_price: U256,
    lltv_wad: u128,
    max_horizon_secs: u64,
) -> Option<u64> {
    if borrow_shares == 0 || borrow_rate_per_sec_wad == 0 || oracle_price.is_zero() {
        return None;
    }
    let hf_now = compute_health_factor(
        collateral,
        borrow_shares,
        total_borrow_assets,
        total_borrow_shares,
        oracle_price,
        lltv_wad,
    )?;
    if hf_now < 1.0 {
        return Some(last_update_ts);
    }

    // Check upper horizon bound first
    let end_bor = project_total_borrow_assets(total_borrow_assets, borrow_rate_per_sec_wad, max_horizon_secs);
    let hf_end = compute_health_factor(
        collateral,
        borrow_shares,
        end_bor,
        total_borrow_shares,
        oracle_price,
        lltv_wad,
    )?;
    if hf_end >= 1.0 {
        return None;
    }

    // Binary search for earliest dt in [1, max_horizon_secs] where HF < 1.0
    let mut lo = 1u64;
    let mut hi = max_horizon_secs;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let proj = project_total_borrow_assets(total_borrow_assets, borrow_rate_per_sec_wad, mid);
        let hf = compute_health_factor(
            collateral,
            borrow_shares,
            proj,
            total_borrow_shares,
            oracle_price,
            lltv_wad,
        )?;
        if hf < 1.0 {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Some(last_update_ts.saturating_add(lo))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lif_matches_report_and_morpho() {
        // 62.5% LLTV -> 12.68%, 77.0% -> 7.41%, 86.0% -> 4.38%, 91.5% -> 2.62%
        assert!((liquidation_bonus_pct(625_000_000_000_000_000) - 0.12676).abs() < 1e-4);
        assert!((liquidation_bonus_pct(770_000_000_000_000_000) - 0.07411).abs() < 1e-4);
        assert!((liquidation_bonus_pct(860_000_000_000_000_000) - 0.04384).abs() < 1e-4);
        assert!((liquidation_bonus_pct(915_000_000_000_000_000) - 0.02617).abs() < 1e-4);
    }

    #[test]
    fn test_solve_accrue_liquidation_timestamp_exact() {
        // 91.5% LLTV position with HF ~ 1.0025 at 5% APR (~1.585e-9/sec) -> ~18 days
        let lltv = 915_000_000_000_000_000u128;
        let price = U256::from(10u64).pow(U256::from(24u64)); // 1:1 for 18-dec col / 6-dec loan
        let col = 1_095_630_000_000_000_000_000_000u128; // ~1,095,630 col -> maxBorrow ~ 1,002,501.45 USDG
        let tot_bor = 1_000_000_000_000u128; // 1,000,000 USDG
        let tot_sh = 1_000_000_000_000_000_000u128;
        let rate_5pct = 1_585_489_599u128; // ~5% APY in WAD/s
        let t0 = 1_796_280_000u64;

        let t_liq = solve_accrue_liquidation_timestamp(
            col,
            tot_sh,
            tot_bor,
            tot_sh,
            t0,
            rate_5pct,
            price,
            lltv,
            60 * 86400,
        )
        .expect("should cross within 60 days");

        let dt = t_liq - t0;
        // At 5% APR, 0.25% takes ~18.2 days (~1,575,000 s)
        assert!(dt > 1_400_000 && dt < 1_800_000, "unexpected dt={dt}");

        // Verify exact boundary: dt-1 is >= 1.0, dt is < 1.0
        let proj_before = project_total_borrow_assets(tot_bor, rate_5pct, dt - 1);
        let proj_at = project_total_borrow_assets(tot_bor, rate_5pct, dt);
        assert!(compute_health_factor(col, tot_sh, proj_before, tot_sh, price, lltv).unwrap() >= 1.0);
        assert!(compute_health_factor(col, tot_sh, proj_at, tot_sh, price, lltv).unwrap() < 1.0);
    }
}
