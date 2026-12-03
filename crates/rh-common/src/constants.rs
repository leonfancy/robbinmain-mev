use alloy::primitives::{Address, address};

/// Robinhood Chain Mainnet Chain ID (0x1237)
pub const CHAIN_ID: u64 = 4663;

/// Arbitrum Nitro / ArbOS 61 ("Elara") System Precompiles
pub const ARB_SYS: Address = address!("0000000000000000000000000000000000000064");
pub const ARB_ADDRESS_TABLE: Address = address!("0000000000000000000000000000000000000066");
pub const ARB_GAS_INFO: Address = address!("000000000000000000000000000000000000006c");
pub const ARB_FILTERED_TX_MANAGER: Address = address!("0000000000000000000000000000000000000074");
pub const NODE_INTERFACE: Address = address!("00000000000000000000000000000000000000c8");

/// Core verified Robinhood Chain Mainnet contracts
pub const MORPHO_BLUE: Address = address!("9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010");
pub const STEAKHOUSE_USDG_VAULT: Address = address!("BeEff033F34C046626B8D0A041844C5d1A5409dd");
pub const UNI_V4_POOL_MANAGER: Address = address!("8366a39CC670B4001A1121B8F6A443A643e40951");
pub const UNI_V4_POSITION_MANAGER: Address = address!("58daec3116aae6d93017baaea7749052e8a04fa7");
pub const UNI_V4_STATE_VIEW: Address = address!("f3334192d15450cdd385c8b70e03f9a6bd9e673b");
pub const UNI_V3_FACTORY: Address = address!("1f7d7550b1b028f7571e69a784071f0205fd2efa");
pub const USDG: Address = address!("5fc5360D0400a0Fd4f2af552ADD042D716F1d168");
pub const WETH: Address = address!("0Bd7D308f8E1639FAb988df18A8011f41EAcAD73");

/// Empirically verified Solidity storage base slots on Chain 4663
pub const MORPHO_POSITION_SLOT: u64 = 2;
pub const MORPHO_MARKET_SLOT: u64 = 3;
pub const UNI_V4_POOLS_SLOT: u64 = 6;

/// Uniswap V4 dynamic fee flag (0x800000)
pub const V4_DYNAMIC_FEE_FLAG: u32 = 0x800000;

/// Arbitrum floor base fee on Robinhood Chain (0.02 gwei)
pub const FLOOR_BASE_FEE_WEI: u128 = 20_000_000;
