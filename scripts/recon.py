#!/usr/bin/env python3
"""
Phase 0 Deep On-Chain Recon & Opportunity Audit for Robinhood Chain (Chain ID 4663).
Uses Python 3 stdlib only so it runs cleanly on any host without external packages.
"""

import base64
import hashlib
import http.client
import json
import os
import socket
import ssl
import struct
import sys
import time
import urllib.error
import urllib.request
from urllib.parse import urlparse

RPC_URL = os.environ.get("RH_RPC_URL", "https://rpc.mainnet.chain.robinhood.com")
SEQ_URL = os.environ.get("RH_SEQ_URL", "https://sequencer.mainnet.chain.robinhood.com")
FEED_HOST = "feed.mainnet.chain.robinhood.com"
ASSETS_API = "https://api.robinhood.com/rhj/assets"
MORPHO_GQL = "https://blue-api.morpho.org/graphql"
BLOCKSCOUT_API = "https://robinhoodchain.blockscout.com/api/v2"

# Verified Chain ID 4663 addresses
ARB_SYS = "0x0000000000000000000000000000000000000064"
ARB_GAS_INFO = "0x000000000000000000000000000000000000006c"
USDG = "0x5fc5360D0400a0Fd4f2af552ADD042D716F1d168"
WETH = "0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73"
MORPHO = "0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010"
STEAKHOUSE_VAULT = "0xBeEff033F34C046626B8D0A041844C5d1A5409dd"
UNI_V4_PM = "0x8366a39CC670B4001A1121B8F6A443A643e40951"
UNI_V3_FACTORY = "0x1f7d7550b1b028f7571e69a784071f0205fd2efa"


def http_json(url: str, payload=None, headers=None, timeout=15):
    hdrs = {"User-Agent": "rh-mev-recon/1.0", "Accept": "application/json"}
    if headers:
        hdrs.update(headers)
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, {"raw": raw[:400]}


def rpc_call(url: str, method: str, params=None, timeout=15):
    _, data = http_json(
        url,
        {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or []},
        timeout=timeout,
    )
    return data


def eth_call_raw(to: str, data: str) -> str:
    res = rpc_call(RPC_URL, "eth_call", [{"to": to, "data": data}, "latest"])
    if "error" in res:
        raise RuntimeError(f"eth_call {to} {data[:10]} failed: {res['error']}")
    return res.get("result", "0x")


def pad_addr(addr: str) -> str:
    return addr.lower().replace("0x", "").rjust(64, "0")


def pad_u256(val: int) -> str:
    return hex(val)[2:].rjust(64, "0")


def test_sequencer_conditional():
    print("\n=== 1. Sequencer eth_sendRawTransactionConditional Probe ===")
    # Send syntactically invalid raw tx with valid conditional options to inspect whether
    # the method exists (-32601) vs rejects tx/options (-32602 / -32003 / -32000).
    for label, url in [("Official Sequencer", SEQ_URL), ("Official Public RPC", RPC_URL)]:
        res = rpc_call(
            url,
            "eth_sendRawTransactionConditional",
            [
                "0x02f85082123780808080808080c080a00000000000000000000000000000000000000000000000000000000000000001a000000000000000000000000000000000000000000000000000000000000001",
                {"timestampMax": hex(int(time.time()) + 5)},
            ],
        )
        print(f"  {label:22s}: {json.dumps(res)[:240]}")


def test_stock_tokens():
    print("\n=== 2. Official /rhj/assets Whitelist & ERC-8056 Check ===")
    try:
        status, resp = http_json(ASSETS_API, timeout=15)
        assets = resp if isinstance(resp, list) else resp.get("assets", resp.get("results", []))
        rh_tokens = []
        pending = []
        for a in assets:
            for dep in a.get("deployments", []):
                if dep.get("chainId") == 4663:
                    entry = {
                        "symbol": a.get("tokenSymbol") or a.get("symbol"),
                        "name": a.get("name"),
                        "address": dep.get("contractAddress"),
                        "currentMultiplier": a.get("currentMultiplier"),
                        "pendingMultiplier": a.get("pendingMultiplier"),
                        "pendingMultiplierEffectiveTime": a.get("pendingMultiplierEffectiveTime"),
                    }
                    rh_tokens.append(entry)
                    if a.get("pendingMultiplier"):
                        pending.append(entry)
        print(f"  Status={status} | Chain 4663 official stock tokens: {len(rh_tokens)}")
        key_syms = {"SPY", "QQQ", "NVDA", "AAPL", "TSLA", "GOOGL", "AMZN", "META", "MSFT", "MU", "SPCX", "GME", "USO"}
        matched = [t for t in rh_tokens if t["symbol"] in key_syms]
        for t in sorted(matched, key=lambda x: x["symbol"]):
            print(f"    {t['symbol']:6s} | {t['address']} | mult={t['currentMultiplier']}")
        if pending:
            print(f"  [ALERT] Pending ERC-8056 multipliers: {len(pending)}")
            for p in pending[:10]:
                print(f"    -> {p['symbol']}: {p['currentMultiplier']} -> {p['pendingMultiplier']} @ {p['pendingMultiplierEffectiveTime']}")
        else:
            print("  No pending ERC-8056 multipliers currently scheduled.")

        # Probe on-chain Stock.sol functions on first matched token (SPY or NVDA)
        if matched:
            sample = matched[0]
            addr = sample["address"]
            # uiMultiplier() -> keccak256("uiMultiplier()")[:4] = wait let's check paused() 0x5c975abb, decimals() 0x313ce567
            for fn_name, sel in [("decimals()", "0x313ce567"), ("paused()", "0x5c975abb")]:
                try:
                    raw = eth_call_raw(addr, sel)
                    print(f"    on-chain {sample['symbol']}.{fn_name} = {int(raw, 16)}")
                except Exception as e:
                    print(f"    on-chain {sample['symbol']}.{fn_name} err: {e}")
        return rh_tokens
    except Exception as e:
        print(f"  /rhj/assets failed: {e}")
        return []


def test_morpho_markets_and_positions():
    print("\n=== 3. Morpho Blue (Chain 4663) Markets, Risky Positions & Liquidations ===")
    # Query Morpho GraphQL API for chainId 4663 markets + positions + recent liquidations
    q_markets = """
    query {
      markets(first: 40, orderBy: SupplyAssetsUsd, orderDirection: Desc, where: { chainId_in: [4663] }) {
        items {
          uniqueKey
          lltv
          oracleAddress
          irmAddress
          loanAsset { symbol address decimals }
          collateralAsset { symbol address decimals }
          state {
            supplyAssetsUsd
            borrowAssetsUsd
            liquidityAssetsUsd
            utilization
            borrowApy
            price
          }
        }
      }
    }
    """
    status, data = http_json(MORPHO_GQL, {"query": q_markets}, timeout=20)
    markets = (((data or {}).get("data") or {}).get("markets") or {}).get("items") or []
    print(f"  Morpho GraphQL status={status} | Markets found: {len(markets)}")
    for m in markets[:18]:
        loan = (m.get("loanAsset") or {}).get("symbol", "?")
        col = (m.get("collateralAsset") or {}).get("symbol", "NONE")
        st = m.get("state") or {}
        lltv = int(m.get("lltv") or 0) / 1e16
        sup = float(st.get("supplyAssetsUsd") or 0)
        bor = float(st.get("borrowAssetsUsd") or 0)
        util = float(st.get("utilization") or 0) * 100
        apy = float(st.get("borrowApy") or 0) * 100
        print(
            f"    {col:12s}/{loan:5s} | LLTV={lltv:5.1f}% | Sup=${sup:12,.0f} | "
            f"Bor=${bor:12,.0f} | Util={util:5.1f}% | APY={apy:5.2f}% | id={m['uniqueKey'][:12]}.."
        )

    # Query risky positions (healthFactor < 1.08, borrowAssetsUsd > 1000)
    q_pos = """
    query {
      marketPositions(
        first: 30,
        orderBy: BorrowAssetsUsd,
        orderDirection: Desc,
        where: { chainId_in: [4663], borrowAssetsUsd_gte: 1000, healthFactor_lte: 1.08 }
      ) {
        items {
          healthFactor
          user { address }
          market {
            uniqueKey
            lltv
            loanAsset { symbol address }
            collateralAsset { symbol address }
          }
          state {
            borrowAssetsUsd
            collateralUsd
            borrowShares
            collateral
          }
        }
      }
    }
    """
    status_p, data_p = http_json(MORPHO_GQL, {"query": q_pos}, timeout=20)
    positions = (((data_p or {}).get("data") or {}).get("marketPositions") or {}).get("items") or []
    print(f"\n  Risky Morpho Positions (HF <= 1.08, Debt >= $1k): {len(positions)} (status={status_p})")
    for p in positions[:20]:
        hf = p.get("healthFactor")
        hf_s = f"{float(hf):.5f}" if hf is not None else "N/A"
        m = p.get("market") or {}
        col = (m.get("collateralAsset") or {}).get("symbol", "?")
        loan = (m.get("loanAsset") or {}).get("symbol", "?")
        st = p.get("state") or {}
        debt = float(st.get("borrowAssetsUsd") or 0)
        col_usd = float(st.get("collateralUsd") or 0)
        user = (p.get("user") or {}).get("address", "?")
        print(
            f"    HF={hf_s} | {col:11s}/{loan:4s} | Debt=${debt:11,.0f} | "
            f"Col=${col_usd:11,.0f} | user={user}"
        )

    # Query recent liquidations on Chain 4663
    q_liq = """
    query {
      transactions(
        first: 15,
        orderBy: Timestamp,
        orderDirection: Desc,
        where: { chainId_in: [4663], type_in: [MarketLiquidation] }
      ) {
        items {
          timestamp
          hash
          user { address }
          data {
            ... on MarketLiquidationTransactionData {
              repaidAssetsUsd
              seizedAssetsUsd
              badDebtAssetsUsd
              liquidator
              market {
                uniqueKey
                loanAsset { symbol }
                collateralAsset { symbol }
              }
            }
          }
        }
      }
    }
    """
    status_l, data_l = http_json(MORPHO_GQL, {"query": q_liq}, timeout=20)
    liqs = (((data_l or {}).get("data") or {}).get("transactions") or {}).get("items") or []
    print(f"\n  Recent Morpho Liquidations on Chain 4663: {len(liqs)} (status={status_l})")
    for l in liqs[:15]:
        d = l.get("data") or {}
        m = d.get("market") or {}
        col = (m.get("collateralAsset") or {}).get("symbol", "?")
        loan = (m.get("loanAsset") or {}).get("symbol", "?")
        ts = time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime(int(l.get("timestamp") or 0)))
        rep = float(d.get("repaidAssetsUsd") or 0)
        sz = float(d.get("seizedAssetsUsd") or 0)
        liq = d.get("liquidator", "?")
        print(f"    {ts} UTC | {col:10s}/{loan:4s} | Repaid=${rep:10,.2f} | Seized=${sz:10,.2f} | liq={liq[:14]}.. | tx={l.get('hash','')[:14]}..")

    return markets, positions


def test_sequencer_feed_sample():
    print("\n=== 4. Live Sequencer Feed (wss://feed.mainnet.chain.robinhood.com) Packet Capture ===")
    try:
        ctx = ssl.create_default_context()
        raw = socket.create_connection((FEED_HOST, 443), timeout=10)
        raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        tls = ctx.wrap_socket(raw, server_hostname=FEED_HOST)
        ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET / HTTP/1.1\r\n"
            f"Host: {FEED_HOST}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {ws_key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n"
            f"Arbitrum-Feed-Client-Version: 2\r\n"
            f"\r\n"
        )
        tls.sendall(req.encode("ascii"))
        # Read HTTP upgrade response headers
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = tls.recv(4096)
            if not chunk:
                break
            buf += chunk
        hdr, rest = buf.split(b"\r\n\r\n", 1)
        print("  Handshake:", hdr.decode("utf-8", errors="replace").splitlines()[0])
        for line in hdr.decode("utf-8", errors="replace").splitlines()[1:]:
            if "arbitrum" in line.lower() or "chain" in line.lower():
                print("   ", line)

        # Read up to 3 WebSocket frames
        def recv_exact(n, extra):
            while len(extra) < n:
                c = tls.recv(65536)
                if not c:
                    raise EOFError("ws closed")
                extra += c
            return extra[:n], extra[n:]

        frames_captured = 0
        t_start = time.perf_counter()
        while frames_captured < 3 and (time.perf_counter() - t_start) < 6.0:
            hdr2, rest = recv_exact(2, rest)
            b0, b1 = hdr2[0], hdr2[1]
            opcode = b0 & 0x0F
            length = b1 & 0x7F
            if length == 126:
                ext, rest = recv_exact(2, rest)
                length = struct.unpack("!H", ext)[0]
            elif length == 127:
                ext, rest = recv_exact(8, rest)
                length = struct.unpack("!Q", ext)[0]
            payload, rest = recv_exact(length, rest)
            if opcode in (1, 2):
                frames_captured += 1
                txt = payload.decode("utf-8", errors="replace")
                obj = json.loads(txt)
                msgs = obj.get("messages") or []
                if msgs:
                    m0 = msgs[0]
                    seq = m0.get("sequenceNumber")
                    msg_meta = m0.get("message") or {}
                    inner = msg_meta.get("message") or {}
                    hdr_m = inner.get("header") or {}
                    l2_b64 = inner.get("l2Msg") or ""
                    l2_bytes = base64.b64decode(l2_b64) if l2_b64 else b""
                    kind_byte = l2_bytes[0] if l2_bytes else None
                    print(
                        f"  Frame #{frames_captured}: version={obj.get('version')} | msgs={len(msgs)} | "
                        f"seq={seq} | header.kind={hdr_m.get('kind')} | ts={hdr_m.get('timestamp')} | "
                        f"l1Blk={hdr_m.get('blockNumber')} | l2Msg_len={len(l2_bytes)} | l2_kind_byte={kind_byte}"
                    )
                    if frames_captured == 1:
                        print(f"    Sample keys: top={list(obj.keys())}, msg0={list(m0.keys())}, header={list(hdr_m.keys())}")
                else:
                    print(f"  Frame #{frames_captured}: {txt[:200]}")
        tls.close()
    except Exception as e:
        print(f"  Sequencer feed capture failed: {e}")


def test_top_dex_pools():
    print("\n=== 5. Top DEX Pools on Robinhood Chain (GeckoTerminal / Blockscout) ===")
    url = "https://api.geckoterminal.com/api/v2/networks/robinhood-chain/pools?page=1"
    try:
        status, data = http_json(url, timeout=15)
        pools = (data or {}).get("data") or []
        print(f"  GeckoTerminal status={status} | Pools returned: {len(pools)}")
        for p in pools[:15]:
            attr = p.get("attributes") or {}
            rel = p.get("relationships") or {}
            dex = ((rel.get("dex") or {}).get("data") or {}).get("id", "?")
            name = attr.get("name", "?")
            addr = attr.get("address", "?")
            vol = float((attr.get("volume_usd") or {}).get("h24") or 0)
            res = float(attr.get("reserve_in_usd") or 0)
            print(f"    {dex:24s} | {name:20s} | 24hVol=${vol:11,.0f} | TVL=${res:11,.0f} | {addr}")
    except Exception as e:
        print(f"  GeckoTerminal failed: {e}")


def main():
    print(f"Robinhood Chain (4663) Phase 0 Recon @ {time.strftime('%Y-%m-%d %H:%M:%S UTC', time.gmtime())}")
    test_sequencer_conditional()
    tokens = test_stock_tokens()
    markets, positions = test_morpho_markets_and_positions()
    test_sequencer_feed_sample()
    test_top_dex_pools()


if __name__ == "__main__":
    main()
