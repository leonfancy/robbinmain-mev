// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {RobinhoodArbExecutor} from "../src/RobinhoodArbExecutor.sol";

interface VmScript {
    function startBroadcast() external;
    function stopBroadcast() external;
    function envAddress(string calldata name) external view returns (address);
}

/// @notice Deploy RobinhoodArbExecutor to Robinhood Chain Mainnet (4663) or Testnet (46630).
/// @dev Usage:
///   forge script script/DeployExecutor.s.sol:DeployExecutor \
///     --rpc-url robinhood --private-key $DEPLOYER_PK --broadcast --verify
contract DeployExecutor {
    VmScript internal constant vm =
        VmScript(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external returns (RobinhoodArbExecutor executor) {
        vm.startBroadcast();
        executor = new RobinhoodArbExecutor();
        vm.stopBroadcast();
    }
}
