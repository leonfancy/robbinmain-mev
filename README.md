# Robinhood Chain (4663) Zero-Capital Atomic Arbitrage & Liquidation Engine

Zero-capital atomic MEV system engineered specifically for **Robinhood Chain Mainnet** (Chain ID `4663`, Arbitrum Orbit / Nitro `v3.11.2`, ArbOS 61 `"Elara"`).

## Architecture Overview

- **`contracts/` (Foundry, Solidity `0.8.26`, `via_ir = true`, `1_000_000` runs)**
  - `RobinhoodArbExecutor.sol`: Single unified executor (`~19.7 KB`) exploiting ArbOS 61 native EIP-1153 transient storage (`tstore`/`tload`), Morpho Blue 0% FlashLoan & optimistic `liquidate()` callbacks, and Uniswap V4 `PoolManager` Flash Accounting.
  - **Key hardened guarantees**:
    - `ArbSys(0x64).arbBlockNumber()` L2 block expiry guard (never relies on L1 `block.number`).
    - EIP-1153 transient context locks (`LOCK_SLOT` + `ACTIVE_V3_POOL_SLOT`) protecting all callbacks.
    - Dynamic post-seize balance split in `onMorphoLiquidate` (immune to 1s `accrueInterest()` drift).
    - Hook-safe V4 `unlockCallback` delta tracking + native ETH (`address(0)`) & ERC-20 dual support.
    - 49–51 byte compact binary `fallback()` dispatcher reducing L1 Blob calldata bytes by 60–75%.
    - Multi-EOA operator whitelist (`setOperator`) separating hot signing keys from `owner` withdrawal rights.
- **`crates/` (Rust Edition 2024, `Alloy 2.7` + `revm 43`)**
  - `rh-common`: Verified Chain `4663` constants, empirically confirmed Morpho (`POSITION_SLOT = 2`, `+1` packed `(borrowShares, collateral)`) and Uniswap V4 (`POOLS_SLOT = 6`) storage slot math, exact Morpho Taylor-compounded `accrueInterest` Health Factor & critical liquidation timestamp (`T_liq`) solver.
  - `rh-feed`: Pure async `tokio-rustls` WebSocket client implementing RFC 7692 `permessage-deflate` (required by Robinhood's `arb-relay`) with Nitro `BroadcastMessage` / `L2MessageKind` recursive decoder and lock-free dual-feed (`primary` + `delayed-feed`) First-to-Arrive deduplication.
  - `rh-state`: Custom `ArbPrecompileProvider` injecting Arbitrum system precompiles (`ArbSys 0x64`, `ArbGasInfo 0x6c`, `ArbAddressTable 0x66`) into `revm`, thread-safe `CachedRpcDb` with hit/miss telemetry, and live `/rhj/assets` official ERC-8056 stock token whitelist watcher (blocking counterfeit stock pools).
  - `rh-strategy`:
    - **Morpho Blue Liquidator**: Tracks active markets & borrowers, computes live `HF` and exact `T_liq` countdowns, builds verified V4/V3 exit routes, binds `knownAccounts` to the borrower's packed `(borrowShares, collateral)` slot, and verifies calldata through Arbitrum-`revm`.
    - **Uniswap V4 Multi-Hop Arb**: Enumerates 2/3/4-hop cycles over strictly whitelisted pools, refreshes `slot0`/`liquidity` in 1 batch call, and enforces 100% `revm` bytecode verification (penetrating dynamic-fee and launchpad V4 Hooks).
  - `rh-executor`: Decoupled `OrderingPolicy` (FCFS zero-tip `cap = 3x baseFee`, auto-hot-switch to PGA profit-share bidding on sustained `eth_maxPriorityFeePerGas > 0`), `rustls` ALPN HTTP/2 Keep-Alive `eth_sendRawTransactionConditional` submitter (`timestampMax` + `knownAccounts` only), Multi-EOA Nonce Pool, dynamic Base Fee & gas-share circuit breakers, and Shadow Mode JSONL recorder.
  - `rh-bot`: Async runtime daemon + HTTP telemetry endpoint (`/status`, `/health`).

## Quickstart

### 1. Run Solidity Unit & Live Chain `4663` Mainnet Fork Tests
```bash
cd contracts
forge test --fork-url https://rpc.mainnet.chain.robinhood.com -vv --gas-report
```

### 2. Run Rust Workspace Tests & Build Release Binary
```bash
cargo test --workspace
cargo build --release --bin rh-bot
```

### 3. Run in Shadow Mode (`dry run`, zero on-chain risk)
```bash
./target/release/rh-bot \
  --config config/mainnet_4663.toml \
  --shadow \
  --metrics-addr 127.0.0.1:9108
```
Inspect live telemetry:
```bash
curl -s http://127.0.0.1:9108/status | jq
```

### 4. Refresh Verified Mainnet Config & On-Chain Recon
```bash
python3 scripts/recon.py
python3 scripts/export_mainnet_config.py > config/mainnet_recon_snapshot.json
python3 scripts/resolve_v4_and_slots.py
python3 scripts/generate_toml.py
```

### 5. Deploy Executor & Go Live (Only After Shadow Mode Validation)
```bash
cd contracts
forge script script/DeployExecutor.s.sol:DeployExecutor \
  --rpc-url robinhood --private-key "$DEPLOYER_PK" --broadcast
```
Set `contracts.executor` in `config/mainnet_4663.toml`, export clean-funded `RH_HOT_KEYS` (Wallet Hygiene for ArbOS 61 `ArbFilteredTransactionsManager 0x74`), and launch with `--live`.
