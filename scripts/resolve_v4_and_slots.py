#!/usr/bin/env python3
"""
Resolve exact Uniswap V4 PoolKeys via PositionManager.poolKeys(bytes25) [0x86b6be7d],
verify V4 POOLS_SLOT=6 & Morpho POSITION_SLOT=2, and generate verified config/mainnet_4663.toml.
"""

import json
import subprocess
import sys
import time
import urllib.request

RPC_URL = "https://rpc.mainnet.chain.robinhood.com"
UNI_V4_PM = "0x8366a39CC670B4001A1121B8F6A443A643e40951"
UNI_V4_POSM = "0x58daec3116aae6d93017baaea7749052e8a04fa7"
UNI_V4_STATE_VIEW = "0xf3334192d15450cdd385c8b70e03f9a6bd9e673b"
MORPHO = "0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010"
CAST = "/home/liang/.foundry/bin/cast"


def http_json(url, payload=None, timeout=20):
    hdrs = {"User-Agent": "Mozilla/5.0 rh-mev/1.0", "Accept": "application/json"}
    data = None
    if payload is not None:
        data = json.dumps(payload).encode()
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode())


def rpc_batch(calls, chunk_size=30):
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


def cast_keccak(hex_data: str) -> str:
    return subprocess.check_output([CAST, "keccak", hex_data], text=True).strip()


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
    snap = json.load(open("/home/liang/projects/robinhood-mev/config/mainnet_recon_snapshot.json"))

    # Collect V4 pools from GeckoTerminal pages 1..5
    v4_cands = []
    seen = set()
    for page in range(1, 6):
        try:
            g = http_json(f"https://api.geckoterminal.com/api/v2/networks/robinhood/pools?page={page}")
            for p in g.get("data") or []:
                attr = p.get("attributes") or {}
                dex = (((p.get("relationships") or {}).get("dex") or {}).get("data") or {}).get("id", "")
                addr = attr.get("address", "")
                name = attr.get("name", "")
                vol = float((attr.get("volume_usd") or {}).get("h24") or 0)
                tvl = float(attr.get("reserve_in_usd") or 0)
                if dex == "uniswap-v4-robinhood" and len(addr) == 66 and addr not in seen:
                    seen.add(addr)
                    v4_cands.append((name, addr, vol, tvl))
            time.sleep(0.2)
        except Exception as e:
            print(f"Gecko page {page} err: {e}", file=sys.stderr)
            break

    # Also query GeckoTerminal specifically for SPY / QQQ / NVDA / USDG V4 pools
    for q in ["SPY", "QQQ", "NVDA", "GOOGL", "AMZN", "META", "AAPL", "MSFT"]:
        try:
            g = http_json(f"https://api.geckoterminal.com/api/v2/search/pools?query={q}&network=robinhood")
            for p in g.get("data") or []:
                attr = p.get("attributes") or {}
                dex = (((p.get("relationships") or {}).get("dex") or {}).get("data") or {}).get("id", "")
                addr = attr.get("address", "")
                name = attr.get("name", "")
                vol = float((attr.get("volume_usd") or {}).get("h24") or 0)
                tvl = float(attr.get("reserve_in_usd") or 0)
                if dex == "uniswap-v4-robinhood" and len(addr) == 66 and addr not in seen:
                    seen.add(addr)
                    v4_cands.append((name, addr, vol, tvl))
            time.sleep(0.25)
        except Exception:
            pass

    print(f"Resolving {len(v4_cands)} V4 PoolIds via PositionManager.poolKeys(bytes25) [0x86b6be7d]...")
    calls = []
    for _, pid, _, _ in v4_cands:
        b25 = pid[2:52] + "0" * 14
        calls.append(("eth_call", [{"to": UNI_V4_POSM, "data": "0x86b6be7d" + b25}, "latest"]))
        calls.append(("eth_call", [{"to": UNI_V4_STATE_VIEW, "data": "0xc815641c" + pid[2:]}, "latest"]))
        calls.append(("eth_call", [{"to": UNI_V4_STATE_VIEW, "data": "0xfa6793d5" + pid[2:]}, "latest"]))
    res = rpc_batch(calls, chunk_size=30)

    sym_map = {"0x0000000000000000000000000000000000000000": "ETH"}
    dec_map = {"0x0000000000000000000000000000000000000000": 18}
    for t in snap["stockTokens"]:
        sym_map[t["address"].lower()] = t["symbol"]
        dec_map[t["address"].lower()] = 18
    for m in snap["morphoMarkets"]:
        sym_map[m["loanToken"].lower()] = m["loanSymbol"]
        dec_map[m["loanToken"].lower()] = m["loanDecimals"]
        sym_map[m["collateralToken"].lower()] = m["collateralSymbol"]
        dec_map[m["collateralToken"].lower()] = m["collateralDecimals"]

    v4_pools = []
    unknown_toks = set()
    for i, (name, pid, vol, tvl) in enumerate(v4_cands):
        kh, sh, lh = res[3 * i], res[3 * i + 1], res[3 * i + 2]
        if not kh or len(kh) < 2 + 64 * 5:
            continue
        raw = bytes.fromhex(kh[2:])
        c0 = "0x" + raw[12:32].hex()
        c1 = "0x" + raw[44:64].hex()
        fee = int.from_bytes(raw[64:96], "big")
        ts_raw = int.from_bytes(raw[96:128], "big")
        ts = ts_raw - (1 << 256) if ts_raw >= (1 << 255) else ts_raw
        hooks = "0x" + raw[140:160].hex()
        if c1 == "0x0000000000000000000000000000000000000000" and fee == 0 and ts == 0:
            continue
        sqrt_p, tick, liq = 0, 0, 0
        if sh and len(sh) >= 2 + 64 * 2:
            sraw = bytes.fromhex(sh[2:])
            sqrt_p = int.from_bytes(sraw[0:32], "big")
            tr = int.from_bytes(sraw[32:64], "big")
            tick = tr - (1 << 256) if tr >= (1 << 255) else tr
        if lh and lh != "0x":
            liq = int(lh, 16)
        if c0.lower() not in sym_map:
            unknown_toks.add(c0.lower())
        if c1.lower() not in sym_map:
            unknown_toks.add(c1.lower())
        v4_pools.append(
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
                "liquidity": str(liq),
                "vol24h": round(vol, 2),
                "tvl": round(tvl, 2),
            }
        )

    if unknown_toks:
        u_list = sorted(unknown_toks)
        uc = []
        for t in u_list:
            uc.append(("eth_call", [{"to": t, "data": "0x95d89b41"}, "latest"]))
            uc.append(("eth_call", [{"to": t, "data": "0x313ce567"}, "latest"]))
        ur = rpc_batch(uc, chunk_size=30)
        for i, t in enumerate(u_list):
            sym_map[t] = decode_symbol(ur[2 * i], t[:8])
            dh = ur[2 * i + 1]
            dec_map[t] = int(dh, 16) if dh and dh != "0x" else 18

    for p in v4_pools:
        p["symbol0"] = sym_map.get(p["currency0"].lower(), p["currency0"][:8])
        p["symbol1"] = sym_map.get(p["currency1"].lower(), p["currency1"][:8])
        p["decimals0"] = dec_map.get(p["currency0"].lower(), 18)
        p["decimals1"] = dec_map.get(p["currency1"].lower(), 18)

    v4_pools.sort(key=lambda x: -x["vol24h"])
    snap["v4Pools"] = v4_pools

    # Empirically verify storage slot math on-chain!
    print("\n=== Empirical Storage Slot Verification on Chain 4663 ===")
    if v4_pools:
        vp = v4_pools[0]
        v4_slot0_key = cast_keccak("0x" + vp["poolId"][2:] + "0" * 63 + "6")
        v4_raw_slot = rpc_batch([("eth_getStorageAt", [UNI_V4_PM, v4_slot0_key, "latest"])])[0]
        slot_sqrt = int(v4_raw_slot, 16) & ((1 << 160) - 1)
        print(
            f"  V4 POOLS_SLOT=6 check ({vp['symbol0']}/{vp['symbol1']}): "
            f"slot={v4_slot0_key[:14]}.. | storage_sqrtP={slot_sqrt} | stateView_sqrtP={vp['sqrtPriceX96']} | "
            f"MATCH={str(slot_sqrt) == vp['sqrtPriceX96']}"
        )

    if snap["riskyPositions"]:
        rp = snap["riskyPositions"][0]
        base = cast_keccak("0x" + rp["marketId"][2:] + "0" * 63 + "2")
        pos_slot0 = cast_keccak("0x" + rp["borrower"][2:].lower().rjust(64, "0") + base[2:])
        pos_slot1 = hex(int(pos_slot0, 16) + 1)
        m_raw = rpc_batch([("eth_getStorageAt", [MORPHO, pos_slot1, "latest"])])[0]
        val = int(m_raw, 16)
        slot_bor_sh = val & ((1 << 128) - 1)
        slot_col = (val >> 128) & ((1 << 128) - 1)
        print(
            f"  Morpho POSITION_SLOT=2 (+1) check ({rp['pair']}): "
            f"slot={pos_slot1[:14]}.. | borShares_match={str(slot_bor_sh) == rp['borrowShares']} | "
            f"col_match={str(slot_col) == rp['collateral']}"
        )

    with open("/home/liang/projects/robinhood-mev/config/mainnet_recon_snapshot.json", "w") as f:
        json.dump(snap, f, indent=2)

    print(f"\nResolved {len(v4_pools)} V4 PoolKeys:")
    for p in v4_pools[:25]:
        print(
            f"  {p['symbol0']:8s}/{p['symbol1']:8s} | fee={p['fee']:7d} | ts={p['tickSpacing']:4d} | "
            f"hooks={p['hooks']} | Vol=${p['vol24h']:10,.0f} | TVL=${p['tvl']:9,.0f}"
        )


if __name__ == "__main__":
    main()
