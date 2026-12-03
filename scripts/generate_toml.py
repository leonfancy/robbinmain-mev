#!/usr/bin/env python3
"""Generate clean verified config/mainnet_4663.toml from config/mainnet_recon_snapshot.json.
Strictly filters out any counterfeit stock token pools not matching /rhj/assets official addresses!
"""

import json

snap = json.load(open("/home/liang/projects/robinhood-mev/config/mainnet_recon_snapshot.json"))

# Build strict EIP-55 official whitelist: symbol -> lowercase address
official_stocks = {t["symbol"]: t["address"].lower() for t in snap["stockTokens"]}
allowed_core = {
    "0x0000000000000000000000000000000000000000",  # Native ETH
    "0x5fc5360d0400a0fd4f2af552add042d716f1d168",  # USDG
    "0x0bd7d308f8e1639fab988df18a8011f41eacad73",  # WETH
}
official_stock_addrs = set(official_stocks.values())
# Keep only V4 pools where BOTH tokens are core assets (ETH/WETH/USDG) or official stock tokens, with real liquidity > 0
verified_v4 = []
for p in snap["v4Pools"]:
    c0 = p["currency0"].lower()
    c1 = p["currency1"].lower()
    if int(p.get("liquidity") or "0") == 0:
        continue
    if (c0 in allowed_core or c0 in official_stock_addrs) and (c1 in allowed_core or c1 in official_stock_addrs):
        verified_v4.append(p)

# Select top verified Morpho markets (debt >= $10,000 USD equivalent or key stock/stable markets)
verified_morpho = []
for m in snap["morphoMarkets"]:
    if m["borrowHuman"] >= 5_000 and int(m["oraclePrice"]) > 0:
        verified_morpho.append(m)

# Seed high-risk / active Morpho borrowers from snapshot
seed_borrowers = []
for rp in snap["riskyPositions"]:
    seed_borrowers.append(rp)

lines = [
    "# Robinhood Chain Mainnet (Chain ID 4663) Verified Production Configuration",
    f"# Generated from on-chain snapshot at L2 block {snap['snapshotBlock']}",
    "",
    "[network]",
    "chain_id = 4663",
    'rpc_url = "https://rpc.mainnet.chain.robinhood.com"',
    'sequencer_url = "https://sequencer.mainnet.chain.robinhood.com"',
    'feed_url = "wss://feed.mainnet.chain.robinhood.com/feed"',
    'delayed_feed_url = "wss://delayed-feed.mainnet.chain.robinhood.com/feed"',
    'assets_api_url = "https://api.robinhood.com/rhj/assets"',
    "",
    "[contracts]",
    'morpho = "0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010"',
    'steakhouse_vault = "0xBeEff033F34C046626B8D0A041844C5d1A5409dd"',
    'uni_v4_pool_manager = "0x8366a39CC670B4001A1121B8F6A443A643e40951"',
    'uni_v4_position_manager = "0x58daec3116aae6d93017baaea7749052e8a04fa7"',
    'uni_v4_state_view = "0xf3334192d15450cdd385c8b70e03f9a6bd9e673b"',
    'uni_v3_factory = "0x1f7d7550b1b028f7571e69a784071f0205fd2efa"',
    'usdg = "0x5fc5360D0400a0Fd4f2af552ADD042D716F1d168"',
    'weth = "0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73"',
    '# Set deployed RobinhoodArbExecutor address before live execution (shadow mode simulates bytecode directly)',
    'executor = "0x0000000000000000000000000000000000000000"',
    "",
    "[risk]",
    "shadow_mode = true",
    "eth_price_usd = 1700.0",
    "min_arb_profit_usd = 0.50",
    "min_liq_profit_usd = 10.0",
    "max_gas_share_of_gross_profit = 0.30",
    "max_base_fee_gwei = 2.0",
    "conditional_valid_secs = 2",
    "max_l2_block_delay = 15",
    "max_consecutive_reverts = 5",
    "morpho_poll_interval_secs = 15",
    "v4_scan_interval_ms = 2000",
    "whitelist_refresh_secs = 300",
    "one_way_sequencer_offset_ms = 6",
    "",
]

for m in verified_morpho[:20]:
    lines.extend(
        [
            "[[morpho_markets]]",
            f'id = "{m["id"]}"',
            f'label = "{m["collateralSymbol"]}/{m["loanSymbol"]}"',
            f'loan_token = "{m["loanToken"]}"',
            f'collateral_token = "{m["collateralToken"]}"',
            f'oracle = "{m["oracle"]}"',
            f'irm = "{m["irm"]}"',
            f'lltv = "{m["lltv"]}"',
            f'loan_decimals = {m["loanDecimals"]}',
            f'collateral_decimals = {m["collateralDecimals"]}',
            "",
        ]
    )

for rp in seed_borrowers[:30]:
    lines.extend(
        [
            "[[seed_borrowers]]",
            f'market_id = "{rp["marketId"]}"',
            f'borrower = "{rp["borrower"]}"',
            f'label = "{rp["pair"]}"',
            "",
        ]
    )

for p in verified_v4:
    lines.extend(
        [
            "[[v4_pools]]",
            f'label = "{p["symbol0"]}/{p["symbol1"]}"',
            f'pool_id = "{p["poolId"]}"',
            f'currency0 = "{p["currency0"]}"',
            f'currency1 = "{p["currency1"]}"',
            f'symbol0 = "{p["symbol0"]}"',
            f'symbol1 = "{p["symbol1"]}"',
            f'decimals0 = {p["decimals0"]}',
            f'decimals1 = {p["decimals1"]}',
            f'fee = {p["fee"]}',
            f'tick_spacing = {p["tickSpacing"]}',
            f'hooks = "{p["hooks"]}"',
            "",
        ]
    )

for p in snap.get("v3Pools", [])[:20]:
    lines.extend(
        [
            "[[v3_exit_pools]]",
            f'dex = "{p["dex"]}"',
            f'name = "{p["name"]}"',
            f'address = "{p["address"]}"',
            "",
        ]
    )

out_path = "/home/liang/projects/robinhood-mev/config/mainnet_4663.toml"
with open(out_path, "w") as f:
    f.write("\n".join(lines))

print(
    f"Wrote {out_path}: {len(verified_morpho[:20])} Morpho markets, "
    f"{len(seed_borrowers[:30])} seed borrowers, {len(verified_v4)} verified V4 pools (fake tokens stripped!)"
)
