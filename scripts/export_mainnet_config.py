#!/usr/bin/env python3
"""
Phase 0 Verified Mainnet (4663) Config Exporter (rate-limit safe, JSON-RPC batched):
- Scans all Morpho Blue CreateMarket & Liquidate events (9.5M-block chunks, polite retry on 429)
- Batches eth_call queries for Morpho markets, oracle prices, and active borrowers' Health Factors
- Resolves exact Uniswap V4 PoolKeys via PositionManager.poolKeys(bytes25) + StateView.getSlot0(bytes32)
- Fetches official /rhj/assets ERC-8056 stock token whitelist
"""

import json
import sys
import time
import urllib.error
import urllib.request

RPC_URL = "https://rpc.mainnet.chain.robinhood.com"
ASSETS_API = "https://api.robinhood.com/rhj/assets"
MORPHO = "0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010"
UNI_V4_PM = "0x8366a39CC670B4001A1121B8F6A443A643e40951"
UNI_V4_POSM = "0x58daec3116aae6d93017baaea7749052e8a04fa7"
UNI_V4_STATE_VIEW = "0xf3334192d15450cdd385c8b70e03f9a6bd9e673b"

TOPIC_CREATE_MARKET = "0xac4b2400f169220b0c0afdde7a0b32e775ba727ea1cb30b35f935cdaab8683ac"
TOPIC_LIQUIDATE = "0xa4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41"
TOPIC_BORROW = "0x570954540bed6b1304a87dfe815a5eda4a648f7097a16240dcd85c9b5fd42a43"


def http_json(url, payload=None, timeout=30, retries=5):
    hdrs = {"User-Agent": "Mozilla/5.0 rh-mev/1.0", "Accept": "application/json"}
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    for attempt in range(retries):
        req = urllib.request.Request(url, data=data, headers=hdrs)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                return json.loads(r.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            if e.code in (429, 502, 503, 504) and attempt + 1 < retries:
                wait = 0.6 * (2**attempt)
                print(f"  HTTP {e.code} on {url[:48]}, backoff {wait:.1f}s...", file=sys.stderr)
                time.sleep(wait)
                continue
            raise


def rpc(method, params=None):
    return http_json(RPC_URL, {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or []})


def rpc_batch(calls, chunk_size=30):
    """calls: list of (method, params). Returns list of result-or-None in exact input order."""
    out = [None] * len(calls)
    for start in range(0, len(calls), chunk_size):
        chunk = calls[start : start + chunk_size]
        payload = [{"jsonrpc": "2.0", "id": start + i, "method": m, "params": p} for i, (m, p) in enumerate(chunk)]
        resp = http_json(RPC_URL, payload)
        if isinstance(resp, list):
            for item in resp:
                idx = item.get("id")
                if isinstance(idx, int) and 0 <= idx < len(out):
                    out[idx] = item.get("result")
        time.sleep(0.15)
    return out


def fetch_logs_chunked(address, topic0, start_blk, end_blk, step=9_500_000):
    out = []
    cur = start_blk
    while cur <= end_blk:
        hi = min(cur + step - 1, end_blk)
        r = rpc("eth_getLogs", [{"address": address, "fromBlock": hex(cur), "toBlock": hex(hi), "topics": [topic0]}])
        out.extend(r.get("result") or [])
        cur = hi + 1
        time.sleep(0.18)
    return out


def decode_symbol(hex_res, fallback):
    if not hex_res or hex_res == "0x":
        return fallback
    try:
        raw = bytes.fromhex(hex_res[2:])
        if len(raw) >= 64:
            off = int.from_bytes(raw[0:32], "big")
            ln = int.from_bytes(raw[off : off + 32], "big")
            s = raw[off + 32 : off + 32 + ln].decode("utf-8", errors="replace").strip("\x00")
            if s:
                return s
        return raw.decode("utf-8", errors="replace").strip("\x00") or fallback
    except Exception:
        return fallback


def main():
    latest = int(rpc("eth_blockNumber")["result"], 16)
    print(f"Latest L2 Block: {latest:,}", file=sys.stderr)

    # 1. All-time Morpho CreateMarket + Liquidate logs
    cm_logs = fetch_logs_chunked(MORPHO, TOPIC_CREATE_MARKET, 0, latest)
    lq_logs = fetch_logs_chunked(MORPHO, TOPIC_LIQUIDATE, 0, latest)
    print(f"Morpho CreateMarket: {len(cm_logs)} | All-time Liquidate: {len(lq_logs)}", file=sys.stderr)

    parsed_mkts = {}
    for lg in cm_logs:
        mid = lg["topics"][1]
        raw = bytes.fromhex(lg["data"][2:])
        loan = "0x" + raw[12:32].hex()
        col = "0x" + raw[44:64].hex()
        oracle = "0x" + raw[76:96].hex()
        irm = "0x" + raw[108:128].hex()
        lltv = int.from_bytes(raw[128:160], "big")
        if col == "0x0000000000000000000000000000000000000000" or lltv == 0:
            continue
        parsed_mkts[mid] = {
            "id": mid,
            "loanToken": loan,
            "collateralToken": col,
            "oracle": oracle,
            "irm": irm,
            "lltv": lltv,
        }

    mkt_list = list(parsed_mkts.values())
    # Batch Morpho.market(id) calls
    mkt_calls = [("eth_call", [{"to": MORPHO, "data": "0x5c60e39a" + m["id"][2:]}, "latest"]) for m in mkt_list]
    mkt_results = rpc_batch(mkt_calls, chunk_size=40)

    active_markets = []
    for m, res in zip(mkt_list, mkt_results):
        if not res or len(res) < 2 + 64 * 5:
            continue
        mraw = bytes.fromhex(res[2:])
        sup = int.from_bytes(mraw[0:32], "big")
        sup_sh = int.from_bytes(mraw[32:64], "big")
        bor = int.from_bytes(mraw[64:96], "big")
        bor_sh = int.from_bytes(mraw[96:128], "big")
        last_upd = int.from_bytes(mraw[128:160], "big")
        if bor == 0:
            continue
        m.update(
            {
                "totalSupplyAssets": sup,
                "totalSupplyShares": sup_sh,
                "totalBorrowAssets": bor,
                "totalBorrowShares": bor_sh,
                "lastUpdate": last_upd,
            }
        )
        active_markets.append(m)

    # Batch oracle.price() + token symbols/decimals for active markets
    uniq_tokens = sorted(
        {m["loanToken"].lower() for m in active_markets} | {m["collateralToken"].lower() for m in active_markets}
    )
    meta_calls = []
    for t in uniq_tokens:
        meta_calls.append(("eth_call", [{"to": t, "data": "0x95d89b41"}, "latest"]))  # symbol()
        meta_calls.append(("eth_call", [{"to": t, "data": "0x313ce567"}, "latest"]))  # decimals()
    for m in active_markets:
        meta_calls.append(("eth_call", [{"to": m["oracle"], "data": "0xa035b1fe"}, "latest"]))  # price()
    meta_res = rpc_batch(meta_calls, chunk_size=40)

    sym_map = {"0x0000000000000000000000000000000000000000": "ETH"}
    dec_map = {"0x0000000000000000000000000000000000000000": 18}
    for i, t in enumerate(uniq_tokens):
        sym_map[t] = decode_symbol(meta_res[2 * i], t[:8])
        d_hex = meta_res[2 * i + 1]
        dec_map[t] = int(d_hex, 16) if d_hex and d_hex != "0x" else 18

    off = 2 * len(uniq_tokens)
    for i, m in enumerate(active_markets):
        p_hex = meta_res[off + i]
        price = int(p_hex, 16) if p_hex and p_hex != "0x" else 0
        ld = dec_map[m["loanToken"].lower()]
        cd = dec_map[m["collateralToken"].lower()]
        m.update(
            {
                "loanSymbol": sym_map[m["loanToken"].lower()],
                "collateralSymbol": sym_map[m["collateralToken"].lower()],
                "loanDecimals": ld,
                "collateralDecimals": cd,
                "oraclePrice": str(price),
                "borrowHuman": m["totalBorrowAssets"] / (10**ld),
                "supplyHuman": m["totalSupplyAssets"] / (10**ld),
                "utilizationPct": (m["totalBorrowAssets"] / m["totalSupplyAssets"] * 100.0)
                if m["totalSupplyAssets"] > 0
                else 0.0,
            }
        )
    active_markets.sort(key=lambda x: -x["borrowHuman"])
    print(f"Active Morpho markets (debt > 0): {len(active_markets)}", file=sys.stderr)

    # 2. Index active borrowers on top 25 markets (last 28M blocks ~32 days)
    top_mkts = {m["id"]: m for m in active_markets[:25]}
    borrow_logs = fetch_logs_chunked(MORPHO, TOPIC_BORROW, max(0, latest - 28_000_000), latest)
    pairs = set()
    for lg in borrow_logs:
        mid = lg["topics"][1]
        if mid in top_mkts:
            on_behalf = "0x" + lg["topics"][2][-40:]
            pairs.add((mid, on_behalf))
    pair_list = sorted(pairs)
    print(f"Unique active (market, borrower) pairs in last ~32d: {len(pair_list)}", file=sys.stderr)

    pos_calls = [
        ("eth_call", [{"to": MORPHO, "data": "0x93c52062" + mid[2:] + u[2:].lower().rjust(64, "0")}, "latest"])
        for mid, u in pair_list[:600]
    ]
    pos_res = rpc_batch(pos_calls, chunk_size=40)

    risky_positions = []
    for (mid, user), res in zip(pair_list[:600], pos_res):
        if not res or len(res) < 2 + 64 * 3:
            continue
        m = top_mkts[mid]
        praw = bytes.fromhex(res[2:])
        bor_sh = int.from_bytes(praw[32:64], "big")
        col = int.from_bytes(praw[64:96], "big")
        if bor_sh == 0:
            continue
        debt_assets = (bor_sh * (m["totalBorrowAssets"] + 1) + (m["totalBorrowShares"] + 10**6) - 1) // (
            m["totalBorrowShares"] + 10**6
        )
        price = int(m["oraclePrice"])
        if debt_assets == 0 or price == 0:
            continue
        max_borrow = (col * price // (10**36)) * m["lltv"] // (10**18)
        hf = max_borrow / debt_assets
        debt_human = debt_assets / (10 ** m["loanDecimals"])
        if debt_human >= 100.0:
            risky_positions.append(
                {
                    "marketId": mid,
                    "pair": f"{m['collateralSymbol']}/{m['loanSymbol']}",
                    "lltvPct": m["lltv"] / 1e16,
                    "borrower": user,
                    "borrowShares": str(bor_sh),
                    "collateral": str(col),
                    "debtHuman": round(debt_human, 2),
                    "hf": round(hf, 6),
                }
            )
    risky_positions.sort(key=lambda x: x["hf"])

    # 3. Discover top Uniswap V4 PoolKeys via PositionManager.poolKeys(bytes25) + StateView.getSlot0
    gecko_pools = []
    for page in [1, 2, 3, 4]:
        try:
            g = http_json(f"https://api.geckoterminal.com/api/v2/networks/robinhood/pools?page={page}")
            gecko_pools.extend(g.get("data") or [])
            time.sleep(0.25)
        except Exception:
            break

    v4_cands = []
    v3_pools = []
    seen_v4 = set()
    for p in gecko_pools:
        attr = p.get("attributes") or {}
        dex = (((p.get("relationships") or {}).get("dex") or {}).get("data") or {}).get("id", "")
        addr = attr.get("address", "")
        name = attr.get("name", "")
        vol = float((attr.get("volume_usd") or {}).get("h24") or 0)
        tvl = float(attr.get("reserve_in_usd") or 0)
        if dex == "uniswap-v4-robinhood" and len(addr) == 66 and addr not in seen_v4:
            seen_v4.add(addr)
            v4_cands.append((name, addr, vol, tvl))
        elif dex in ("uniswap-v3-robinhood", "aero-slipstream-robinhood", "ramses-v3-robinhood") and len(addr) == 42:
            v3_pools.append({"dex": dex, "name": name, "address": addr, "vol24h": round(vol, 2), "tvl": round(tvl, 2)})

    v4_calls = []
    for _, pid, _, _ in v4_cands:
        b25_padded = pid[2:52] + "0" * 14
        v4_calls.append(("eth_call", [{"to": UNI_V4_POSM, "data": "0xc0392329" + b25_padded}, "latest"]))
        v4_calls.append(("eth_call", [{"to": UNI_V4_STATE_VIEW, "data": "0xc815641c" + pid[2:]}, "latest"]))
    v4_res = rpc_batch(v4_calls, chunk_size=30)

    v4_tokens = set()
    v4_keys = []
    for i, (name, pid, vol, tvl) in enumerate(v4_cands):
        k_hex = v4_res[2 * i]
        s_hex = v4_res[2 * i + 1]
        if not k_hex or len(k_hex) < 2 + 64 * 5:
            continue
        raw = bytes.fromhex(k_hex[2:])
        c0 = "0x" + raw[12:32].hex()
        c1 = "0x" + raw[44:64].hex()
        fee = int.from_bytes(raw[64:96], "big")
        ts_raw = int.from_bytes(raw[96:128], "big")
        ts = ts_raw - (1 << 256) if ts_raw >= (1 << 255) else ts_raw
        hooks = "0x" + raw[140:160].hex()
        if c1 == "0x0000000000000000000000000000000000000000" and fee == 0 and ts == 0:
            continue
        sqrt_p = 0
        tick = 0
        if s_hex and len(s_hex) >= 2 + 64 * 2:
            sraw = bytes.fromhex(s_hex[2:])
            sqrt_p = int.from_bytes(sraw[0:32], "big")
            t_raw = int.from_bytes(sraw[32:64], "big")
            tick = t_raw - (1 << 256) if t_raw >= (1 << 255) else t_raw
        v4_tokens.add(c0.lower())
        v4_tokens.add(c1.lower())
        v4_keys.append(
            {
                "name": name,
                "poolId": pid,
                "currency0": c0,
                "currency1": c1,
                "fee": fee,
                "tickSpacing": ts,
                "hooks": hooks,
                "sqrtPriceX96": str(sqrt_p),
                "tick": tick,
                "vol24h": round(vol, 2),
                "tvl": round(tvl, 2),
            }
        )

    missing_toks = [t for t in sorted(v4_tokens) if t not in sym_map]
    if missing_toks:
        t_calls = []
        for t in missing_toks:
            t_calls.append(("eth_call", [{"to": t, "data": "0x95d89b41"}, "latest"]))
            t_calls.append(("eth_call", [{"to": t, "data": "0x313ce567"}, "latest"]))
        t_res = rpc_batch(t_calls, chunk_size=30)
        for i, t in enumerate(missing_toks):
            sym_map[t] = decode_symbol(t_res[2 * i], t[:8])
            dh = t_res[2 * i + 1]
            dec_map[t] = int(dh, 16) if dh and dh != "0x" else 18

    for k in v4_keys:
        k["symbol0"] = sym_map.get(k["currency0"].lower(), k["currency0"][:8])
        k["symbol1"] = sym_map.get(k["currency1"].lower(), k["currency1"][:8])

    # 4. Official stock tokens whitelist
    assets_resp = http_json(ASSETS_API)
    assets = assets_resp if isinstance(assets_resp, list) else assets_resp.get("assets", [])
    stock_tokens = []
    for a in assets:
        for dep in a.get("deployments", []):
            if dep.get("chainId") == 4663:
                stock_tokens.append(
                    {
                        "symbol": a.get("tokenSymbol") or a.get("symbol"),
                        "address": dep.get("contractAddress"),
                        "currentMultiplier": a.get("currentMultiplier"),
                        "pendingMultiplier": a.get("pendingMultiplier"),
                        "pendingMultiplierEffectiveTime": a.get("pendingMultiplierEffectiveTime"),
                    }
                )

    result = {
        "snapshotBlock": latest,
        "snapshotTimestamp": int(time.time()),
        "morphoTotalLiquidations": len(lq_logs),
        "recentLiquidations": [
            {
                "block": int(lg["blockNumber"], 16),
                "marketId": lg["topics"][1],
                "liquidator": "0x" + lg["topics"][2][-40:],
                "borrower": "0x" + lg["topics"][3][-40:],
                "repaidAssets": str(int.from_bytes(bytes.fromhex(lg["data"][2:])[0:32], "big")),
                "seizedAssets": str(int.from_bytes(bytes.fromhex(lg["data"][2:])[64:96], "big")),
                "txHash": lg["transactionHash"],
            }
            for lg in lq_logs[-20:]
        ],
        "morphoMarkets": active_markets[:35],
        "riskyPositions": risky_positions[:60],
        "v4Pools": v4_keys,
        "v3Pools": v3_pools[:40],
        "stockTokenCount": len(stock_tokens),
        "stockTokens": stock_tokens,
    }
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
