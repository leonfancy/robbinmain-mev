use revm::context::Cfg;
use revm::context_interface::ContextTr;
use revm::handler::{
    EthPrecompiles, PrecompileProvider, precompile_output_to_interpreter_result,
};
use revm::interpreter::{CallInputs, InterpreterResult};
use revm::precompile::PrecompileOutput;
use revm::primitives::{Address, AddressSet, Bytes, U256, hardfork::SpecId};
use rh_common::{ARB_ADDRESS_TABLE, ARB_GAS_INFO, ARB_SYS, CHAIN_ID, FLOOR_BASE_FEE_WEI};

/// Arbitrum Nitro / ArbOS 61 Precompile Provider for `revm`.
/// Wraps standard Ethereum precompiles (`0x01..0x0a`) and adds Arbitrum system precompiles:
/// - `ArbSys` (`0x64`): `arbBlockNumber()` (`0xa3b1b31d`), `arbChainID()` (`0xd127f54a`)
/// - `ArbGasInfo` (`0x6c`): `getMinimumGasPrice()` (`0xf918379a`), `getL1BaseFeeEstimate()` (`0xf5d6ded7`)
/// - `ArbAddressTable` (`0x66`): warm address registration
#[derive(Debug, Clone)]
pub struct ArbPrecompileProvider {
    eth: EthPrecompiles,
    warm: AddressSet,
    pub l2_block_number: u64,
    pub chain_id: u64,
    pub min_gas_price_wei: u128,
    pub l1_base_fee_est_wei: u128,
}

impl ArbPrecompileProvider {
    pub fn new(
        spec: SpecId,
        l2_block_number: u64,
        min_gas_price_wei: u128,
        l1_base_fee_est_wei: u128,
    ) -> Self {
        let eth = EthPrecompiles::new(spec);
        let warm = build_warm_set(&eth);
        Self {
            eth,
            warm,
            l2_block_number,
            chain_id: CHAIN_ID,
            min_gas_price_wei: min_gas_price_wei.max(FLOOR_BASE_FEE_WEI),
            l1_base_fee_est_wei,
        }
    }

    fn execute_arb_sys(&self, input: &[u8], reservoir: u64) -> PrecompileOutput {
        if input.len() < 4 {
            return PrecompileOutput::revert(100, Bytes::new(), reservoir);
        }
        let sel: [u8; 4] = [input[0], input[1], input[2], input[3]];
        match sel {
            // arbBlockNumber() -> 0xa3b1b31d
            [0xa3, 0xb1, 0xb3, 0x1d] => {
                let bytes = U256::from(self.l2_block_number).to_be_bytes::<32>();
                PrecompileOutput::new(100, Bytes::copy_from_slice(&bytes), reservoir)
            }
            // arbChainID() -> 0xd127f54a
            [0xd1, 0x27, 0xf5, 0x4a] => {
                let bytes = U256::from(self.chain_id).to_be_bytes::<32>();
                PrecompileOutput::new(100, Bytes::copy_from_slice(&bytes), reservoir)
            }
            _ => PrecompileOutput::revert(100, Bytes::new(), reservoir),
        }
    }

    fn execute_arb_gas_info(&self, input: &[u8], reservoir: u64) -> PrecompileOutput {
        if input.len() < 4 {
            return PrecompileOutput::revert(100, Bytes::new(), reservoir);
        }
        let sel: [u8; 4] = [input[0], input[1], input[2], input[3]];
        match sel {
            // getMinimumGasPrice() -> 0xf918379a
            [0xf9, 0x18, 0x37, 0x9a] => {
                let bytes = U256::from(self.min_gas_price_wei).to_be_bytes::<32>();
                PrecompileOutput::new(100, Bytes::copy_from_slice(&bytes), reservoir)
            }
            // getL1BaseFeeEstimate() -> 0xf5d6ded7
            [0xf5, 0xd6, 0xde, 0xd7] => {
                let bytes = U256::from(self.l1_base_fee_est_wei).to_be_bytes::<32>();
                PrecompileOutput::new(100, Bytes::copy_from_slice(&bytes), reservoir)
            }
            _ => PrecompileOutput::revert(100, Bytes::new(), reservoir),
        }
    }
}

fn build_warm_set(eth: &EthPrecompiles) -> AddressSet {
    let mut set = eth.warm_addresses().clone();
    set.insert(ARB_SYS);
    set.insert(ARB_GAS_INFO);
    set.insert(ARB_ADDRESS_TABLE);
    set
}

impl<CTX: ContextTr> PrecompileProvider<CTX> for ArbPrecompileProvider {
    type Output = InterpreterResult;

    fn set_spec(&mut self, spec: <CTX::Cfg as Cfg>::Spec) -> bool {
        let changed = <EthPrecompiles as PrecompileProvider<CTX>>::set_spec(&mut self.eth, spec);
        if changed {
            self.warm = build_warm_set(&self.eth);
        }
        changed
    }

    fn run(
        &mut self,
        context: &mut CTX,
        inputs: &CallInputs,
    ) -> Result<Option<Self::Output>, String> {
        let target = inputs.bytecode_address;
        if target == ARB_SYS {
            let data = inputs.input.as_bytes(context);
            let out = self.execute_arb_sys(&data, inputs.reservoir);
            return Ok(Some(precompile_output_to_interpreter_result(
                out,
                inputs.gas_limit,
            )));
        }
        if target == ARB_GAS_INFO {
            let data = inputs.input.as_bytes(context);
            let out = self.execute_arb_gas_info(&data, inputs.reservoir);
            return Ok(Some(precompile_output_to_interpreter_result(
                out,
                inputs.gas_limit,
            )));
        }
        <EthPrecompiles as PrecompileProvider<CTX>>::run(&mut self.eth, context, inputs)
    }

    fn warm_addresses(&self) -> &AddressSet {
        &self.warm
    }

    fn contains(&self, address: &Address) -> bool {
        self.warm.contains(address)
    }
}
