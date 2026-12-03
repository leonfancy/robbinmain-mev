use crate::precompiles::ArbPrecompileProvider;
use revm::context::{Context, Evm, FrameStack, TxEnv};
use revm::context_interface::result::{ExecutionResult, Output};
use revm::database::{CacheDB, EmptyDB};
use revm::database_interface::DatabaseRef;
use revm::handler::{ExecuteEvm, MainContext, instructions::EthInstructions};
use revm::primitives::{Address, Bytes, TxKind, U256, hardfork::SpecId};
use rh_common::{CHAIN_ID, FLOOR_BASE_FEE_WEI};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct SimResult {
    pub success: bool,
    pub gas_used: u64,
    pub output: Bytes,
    pub revert_reason: Option<String>,
    pub elapsed_us: u64,
}

/// Arbitrum-aware in-memory `revm` simulator with `ArbSys(0x64)` and `ArbGasInfo(0x6c)` precompiles.
/// Every non-zero V4 Hook (Fables / Pons) and Morpho liquidation route MUST pass full bytecode
/// execution here before any transaction is signed or recorded.
pub struct ArbEvmSimulator;

impl ArbEvmSimulator {
    /// Simulate an arbitrary call against any `DatabaseRef` (e.g. `CachedRpcDb` or in-memory `CacheDB`)
    /// with full Arbitrum precompile support (`ArbSys(0x64)` returning `l2_block_number`).
    pub fn simulate_call<DB>(
        db: DB,
        caller: Address,
        target: Address,
        calldata: Bytes,
        value: U256,
        gas_limit: u64,
        l2_block_number: u64,
        l2_timestamp: u64,
        base_fee_wei: u128,
    ) -> anyhow::Result<SimResult>
    where
        DB: DatabaseRef,
        DB::Error: std::fmt::Debug + std::fmt::Display + Send + Sync + 'static,
    {
        let t0 = Instant::now();
        let mut cache_db = CacheDB::new(db);
        // Ensure ephemeral simulation caller always has ETH balance for gas while keeping real block.basefee
        cache_db.insert_account_info(
            caller,
            revm::state::AccountInfo {
                balance: U256::from(100_000_000_000_000_000_000u128), // 100 ETH
                ..Default::default()
            },
        );
        let spec = SpecId::CANCUN;

        let ctx = Context::mainnet()
            .with_db(cache_db)
            .modify_cfg_chained(|cfg| {
                cfg.chain_id = CHAIN_ID;
                cfg.spec = spec;
                cfg.limit_contract_code_size = Some(98_304); // ArbOS 61 ("Elara") 96 KB limit
                cfg.disable_nonce_check = true;
            })
            .modify_block_chained(|blk| {
                blk.number = U256::from(l2_block_number);
                blk.timestamp = U256::from(l2_timestamp);
                blk.basefee = base_fee_wei.min(u64::MAX as u128) as u64;
            });

        let arb_precompiles = ArbPrecompileProvider::new(
            spec,
            l2_block_number,
            FLOOR_BASE_FEE_WEI,
            0,
        );

        let mut evm = Evm {
            ctx,
            inspector: (),
            instruction: EthInstructions::new_mainnet_with_spec(spec),
            precompiles: arb_precompiles,
            frame_stack: FrameStack::new_prealloc(8),
        };

        let tx = TxEnv::builder()
            .caller(caller)
            .kind(TxKind::Call(target))
            .data(calldata)
            .value(value)
            .gas_limit(gas_limit)
            .gas_price(base_fee_wei)
            .chain_id(Some(CHAIN_ID))
            .build()
            .map_err(|e| anyhow::anyhow!("TxEnv build error: {e:?}"))?;

        let res = evm
            .transact_one(tx)
            .map_err(|e| anyhow::anyhow!("revm execution error: {e:?}"))?;
        let elapsed_us = t0.elapsed().as_micros() as u64;

        match res {
            ExecutionResult::Success {
                gas,
                output: Output::Call(out),
                ..
            } => Ok(SimResult {
                success: true,
                gas_used: gas.tx_gas_used(),
                output: out,
                revert_reason: None,
                elapsed_us,
            }),
            ExecutionResult::Success { gas, .. } => Ok(SimResult {
                success: true,
                gas_used: gas.tx_gas_used(),
                output: Bytes::new(),
                revert_reason: None,
                elapsed_us,
            }),
            ExecutionResult::Revert { gas, output, .. } => Ok(SimResult {
                success: false,
                gas_used: gas.tx_gas_used(),
                revert_reason: Some(format!("0x{}", hex::encode(&output))),
                output,
                elapsed_us,
            }),
            ExecutionResult::Halt { reason, gas, .. } => Ok(SimResult {
                success: false,
                gas_used: gas.tx_gas_used(),
                output: Bytes::new(),
                revert_reason: Some(format!("Halt({reason:?})")),
                elapsed_us,
            }),
        }
    }

    /// Smoke-test helper creating an empty in-memory DB.
    pub fn empty_db() -> CacheDB<EmptyDB> {
        CacheDB::new(EmptyDB::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use rh_common::{ARB_GAS_INFO, ARB_SYS};

    #[test]
    fn test_arbsys_and_arbgasinfo_precompiles_work_in_revm() {
        let db = EmptyDB::default();
        let caller = address!("1111111111111111111111111111111111111111");

        // Call ArbSys(0x64).arbBlockNumber() -> 0xa3b1b31d
        let res = ArbEvmSimulator::simulate_call(
            db,
            caller,
            ARB_SYS,
            Bytes::from_static(&[0xa3, 0xb1, 0xb3, 0x1d]),
            U256::ZERO,
            100_000,
            128_781_528,
            1_796_280_000,
            20_000_000,
        )
        .unwrap();

        assert!(res.success, "ArbSys.arbBlockNumber() must succeed in revm");
        assert_eq!(res.output.len(), 32);
        let blk = U256::from_be_slice(&res.output).to::<u64>();
        assert_eq!(blk, 128_781_528);

        // Call ArbGasInfo(0x6c).getMinimumGasPrice() -> 0xf918379a
        let res2 = ArbEvmSimulator::simulate_call(
            EmptyDB::default(),
            caller,
            ARB_GAS_INFO,
            Bytes::from_static(&[0xf9, 0x18, 0x37, 0x9a]),
            U256::ZERO,
            100_000,
            128_781_528,
            1_796_280_000,
            20_000_000,
        )
        .unwrap();
        assert!(res2.success);
        assert_eq!(U256::from_be_slice(&res2.output).to::<u128>(), 20_000_000);
    }
}
