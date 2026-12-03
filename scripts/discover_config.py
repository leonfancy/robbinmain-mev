#!/usr/bin/env python3
"""
Phase 0 Part 3:
1) Connect to wss://feed.mainnet.chain.robinhood.com with permessage-deflate & decode real BroadcastMessage.
2) Introspect & query Morpho Blue GraphQL (Chain 4663) for markets, risky positions, and recent liquidations.
3) Discover top V4/V3/Aero/Ramses pools + verify Morpho POSITION_SLOT=2 and V4 POOLS_SLOT=6 via eth_getStorageAt.
"""

import base64
import json
import os
import socket
import ssl
import struct
import time
import urllib.error
import urllib.request
import zlib

RPC_URL = "https://rpc.mainnet.chain.robinhood.com"
FEED_HOST = "feed.mainnet.chain.robinhood.com"
MORPHO_GQL = "https://blue-api.morpho.org/graphql"
ASSETS_API = "https://api.robinhood.com/rhj/assets"
MORPHO = "0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010"
UNI_V4_PM = "0x8366a39CC670B4001A1121B8F6A443A643e40951"


def http_json(url, payload=None, headers=None, timeout=20):
    hdrs = {"User-Agent": "Mozilla/5.0 rh-mev/1.0", "Accept": "application/json"}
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
            return e.code, {"raw": raw[:600]}


def capture_live_feed():
    print("=== 1. Live Nitro Sequencer Feed (permessage-deflate) ===")
    ctx = ssl.create_default_context()
    raw = socket.create_connection((FEED_HOST, 443), timeout=10)
    raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    tls = ctx.wrap_socket(raw, server_hostname=FEED_HOST)
    ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
    req = (
        f"GET /feed HTTP/1.1\r\n"
        f"Host: {FEED_HOST}\r\n"
        f"Upgrade: websocket\r\n"
        f"Connection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {ws_key}\r\n"
        f"Sec-WebSocket-Version: 13\r\n"
        f"Sec-WebSocket-Extensions: permessage-deflate; client_no_context_takeover; server_no_context_takeover\r\n"
        f"Arbitrum-Feed-Client-Version: 2\r\n"
        f"Arbitrum-Chain-Id: 4663\r\n"
        f"\r\n"
    )
    tls.sendall(req.encode("ascii"))
    tls.settimeout(8.0)
    buf = b""
    while b"\r\n\r\n" not in buf:
        buf += tls.recv(4096)
    hdr, rest = buf.split(b"\r\n\r\n", 1)
    print("  Handshake:\n  " + hdr.decode("utf-8", errors="replace").replace("\r\n", "\n  "))
    if b"101 " not in hdr[:32]:
        tls.close()
        return

    def recv_exact(n, extra):
        while len(extra) < n:
            c = tls.recv(65536)
            if not c:
                raise EOFError("ws closed")
            extra += c
        return extra[:n], extra[n:]

    # RFC 7692 permessage-deflate persistent or no-context decompressor
    no_ctx = b"server_no_context_takeover" in hdr.lower()
    decomp = zlib.decompressobj(-zlib.MAX_WBITS)
    captured = 0
    while captured < 5:
        h2, rest = recv_exact(2, rest)
        b0, b1 = h2[0], h2[1]
        rsv1 = bool(b0 & 0x40)
        opcode = b0 & 0x0F
        length = b1 & 0x7F
        if length == 126:
            ext, rest = recv_exact(2, rest)
            length = struct.unpack("!H", ext)[0]
        elif length == 127:
            ext, rest = recv_exact(8, rest)
            length = struct.unpack("!Q", ext)[0]
        payload, rest = recv_exact(length, rest)
        if opcode == 9:  # ping -> pong
            continue
        if opcode in (1, 2):
            if rsv1:
                if no_ctx:
                    decomp = zlib.decompressobj(-zlib.MAX_WBITS)
                data = decomp.decompress(payload + b"\x00\x00\xff\xff")
            else:
                data = payload
            txt = data.decode("utf-8", errors="replace")
            obj = json.loads(txt)
            msgs = obj.get("messages") or []
            if msgs:
                captured += 1
                m0 = msgs[0]
                seq = m0.get("sequenceNumber")
                msg_meta = m0.get("message") or {}
                inner = msg_meta.get("message") or {}
                hdr_m = inner.get("header") or {}
                l2_b64 = inner.get("l2Msg") or ""
                l2_bytes = base64.b64decode(l2_b64) if l2_b64 else b""
                kind_byte = l2_bytes[0] if l2_bytes else None
                print(
                    f"  Frame #{captured}: ver={obj.get('version')} | msgs={len(msgs)} | seq={seq} | "
                    f"hdr.kind={hdr_m.get('kind')} | ts={hdr_m.get('timestamp')} | l1Blk={hdr_m.get('blockNumber')} | "
                    f"l2_len={len(l2_bytes)} | l2_kind={kind_byte} | rsv1={rsv1}"
                )
                if captured == 1:
                    print(f"    Raw sample (first 500 chars): {txt[:500]}")
    tls.close()


def introspect_and_query_morpho():
    print("\n=== 2. Morpho Blue GraphQL Introspection & Live Audit (Chain 4663) ===")
    q_intro = """
    query {
      qType: __type(name: "Query") { fields { name } }
      mType: __type(name: "Market") { fields { name } }
      mpType: __type(name: "MarketPosition") { fields { name } }
    }
    """
    st, d = http_json(MORPHO_GQL, {"query": q_intro})
    if st == 200 and "data" in d:
        q_fields = [f["name"] for f in (d["data"]["qType"] or {}).get("fields", [])]
        m_fields = [f["name"] for f in (d["data"]["mType"] or {}).get("fields", [])]
        mp_fields = [f["name"] for f in (d["data"]["mpType"] or {}).get("fields", [])]
        print("  Query fields (subset):", [f for f in q_fields if any(k in f.lower() for k in ["market", "pos", "tx", "trans", "liq", "vault"])])
        print("  Market fields:", m_fields)
        print("  MarketPosition fields:", mp_fields)
    else:
        print("  Introspection failed:", st, str(d)[:300])
        return

    # Query markets with real field names
    key_field = "marketId" if "marketId" in m_fields else ("uniqueKey" if "uniqueKey" in m_fields else "id")
    oracle_field = "oracle { address }" if "oracle" in m_fields else "oracleAddress"
    q_markets = f"""
    query {{
      markets(first: 50, orderBy: SupplyAssetsUsd, orderDirection: Desc, where: {{ chainId_in: [4663] }}) {{
        items {{
          {key_field}
          lltv
          irmAddress
          {oracle_field}
          loanAsset {{ symbol address decimals }}
          collateralAsset {{ symbol address decimals }}
          state {{
            supplyAssetsUsd
            borrowAssetsUsd
            liquidityAssetsUsd
            utilization
            borrowApy
            price
          }}
        }}
      }}
    }}
    """
    st1, d1 = http_json(MORPHO_GQL, {"query": q_markets})
    if st1 != 200 or "errors" in d1:
        print("  Markets query err:", st1, json.dumps(d1)[:500])
        return

    markets = d1["data"]["markets"]["items"]
    print(f"\n  Active Morpho Markets on Chain 4663: {len(markets)}")
    for m in markets[:25]:
        loan = (m.get("loanAsset") or {}).get("symbol", "?")
        col = (m.get("collateralAsset") or {}).get("symbol", "NONE")
        stm = m.get("state") or {}
        lltv = int(m.get("lltv") or 0) / 1e16
        sup = float(stm.get("supplyAssetsUsd") or 0)
        bor = float(stm.get("borrowAssetsUsd") or 0)
        util = float(stm.get("utilization") or 0) * 100
        apy = float(stm.get("borrowApy") or 0) * 100
        mk = m.get(key_field)
        orc = (m.get("oracle") or {}).get("address") if isinstance(m.get("oracle"), dict) else m.get("oracleAddress")
        print(
            f"    {col:12s}/{loan:5s} | LLTV={lltv:5.1f}% | Sup=${sup:12,.0f} | "
            f"Bor=${bor:12,.0f} | Util={util:5.1f}% | APY={apy:5.2f}% | id={mk} | oracle={orc}"
        )

    # Query risky positions
    q_pos = f"""
    query {{
      marketPositions(
        first: 40,
        orderBy: BorrowShares,
        orderDirection: Desc,
        where: {{ chainId_in: [4663], healthFactor_lte: 1.08, healthFactor_gte: 0.01 }}
      ) {{
        items {{
          healthFactor
          user {{ address }}
          market {{
            {key_field}
            lltv
            loanAsset {{ symbol address }}
            collateralAsset {{ symbol address }}
          }}
          state {{
            borrowAssetsUsd
            collateralUsd
            borrowShares
            collateral
          }}
        }}
      }}
    }}
    """
    st2, d2 = http_json(MORPHO_GQL, {"query": q_pos})
    if st2 != 200 or "errors" in d2:
        print("  Positions query err:", st2, json.dumps(d2)[:500])
    else:
        pos = d2["data"]["marketPositions"]["items"]
        print(f"\n  Risky Morpho Positions (HF <= 1.08): {len(pos)}")
        for p in pos[:25]:
            hf = float(p.get("healthFactor") or 0)
            m = p.get("market") or {}
            col = (m.get("collateralAsset") or {}).get("symbol", "?")
            loan = (m.get("loanAsset") or {}).get("symbol", "?")
            stp = p.get("state") or {}
            debt = float(stp.get("borrowAssetsUsd") or 0)
            col_usd = float(stp.get("collateralUsd") or 0)
            user = (p.get("user") or {}).get("address", "?")
            print(
                f"    HF={hf:.6f} | {col:11s}/{loan:4s} | Debt=${debt:11,.0f} | "
                f"Col=${col_usd:11,.0f} | user={user} | mkt={str(m.get(key_field,''))[:12]}.."
            )

    # Query recent liquidations via on-chain RPC logs on MORPHO
    # Liquidate(bytes32 indexed id, address indexed caller, address indexed borrower, uint256 repaidAssets, uint256 repaidShares, uint256 seizedAssets, uint256 badDebtAssets, uint256 badDebtShares)
    # keccak256("Liquidate(bytes32,address,address,uint256,uint256,uint256,uint256,uint256)") = 0xa4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41
    print("\n=== 3. On-Chain Morpho Liquidate Events (recent 500,000 blocks ~14 hours) ===")
    _, blk_d = http_json(RPC_URL, {"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []})
    latest = int(blk_d["result"], 16)
    liq_topic = "0xa4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41"
    for span_blocks in [100_000, 500_000]:
        _, lres = http_json(
            RPC_URL,
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_getLogs",
                "params": [
                    {
                        "address": MORPHO,
                        "fromBlock": hex(latest - span_blocks),
                        "toBlock": hex(latest),
                        "topics": [liq_topic],
                    }
                ],
            },
        )
        if "result" in lres:
            logs = lres["result"]
            print(f"  Last {span_blocks:,} blocks (~{span_blocks*0.1/3600:.1f}h): {len(logs)} Morpho Liquidate events")
            for lg in logs[-10:]:
                mkt_id = lg["topics"][1]
                caller = "0x" + lg["topics"][2][-40:]
                borrower = "0x" + lg["topics"][3][-40:]
                raw_data = bytes.fromhex(lg["data"][2:])
                repaid = int.from_bytes(raw_data[0:32], "big")
                seized = int.from_bytes(raw_data[64:96], "big")
                blk_n = int(lg["blockNumber"], 16)
                print(
                    f"    blk={blk_n:,} | mkt={mkt_id[:12]}.. | liq={caller} | "
                    f"borrower={borrower[:12]}.. | repaid_raw={repaid} | seized_raw={seized} | tx={lg['transactionHash']}"
                )
            break
        else:
            print(f"  span {span_blocks} err: {lres.get('error')}")


def probe_stock_v4_pools():
    print("\n=== 4. Top Stock & Cross Pools on GeckoTerminal (robinhood) ===")
    for page in [1, 2, 3]:
        st, d = http_json(f"https://api.geckoterminal.com/api/v2/networks/robinhood/pools?page={page}")
        if st != 200:
            break
        for p in d.get("data", []):
            attr = p.get("attributes") or {}
            rel = p.get("relationships") or {}
            dex = ((rel.get("dex") or {}).get("data") or {}).get("id", "?")
            name = attr.get("name", "?")
            if any(s in name.upper() for s in ["SPY", "QQQ", "NVDA", "AAPL", "GOOGL", "AMZN", "META", "MSFT", "TSLA", "SYRUP", "USDE", "MGLO"]):
                vol = float((attr.get("volume_usd") or {}).get("h24") or 0)
                res = float(attr.get("reserve_in_usd") or 0)
                addr = attr.get("address", "?")
                print(f"    {dex:26s} | {name:22s} | 24hVol=${vol:10,.0f} | TVL=${res:10,.0f} | {addr}")


if __name__ == "__main__":
    capture_live_feed()
    introspect_and_query_morpho()
    probe_stock_v4_pools()
