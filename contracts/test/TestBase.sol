// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

interface Vm {
    function createSelectFork(string calldata urlOrAlias) external returns (uint256);
    function prank(address msgSender) external;
    function startPrank(address msgSender) external;
    function stopPrank() external;
    function deal(address to, uint256 give) external;
    function etch(address target, bytes calldata newRuntimeBytecode) external;
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
    function clearMockedCalls() external;
    function expectRevert(bytes4 revertData) external;
    function expectRevert(bytes calldata revertData) external;
    function expectRevert() external;
    function warp(uint256 newTimestamp) external;
    function store(address target, bytes32 slot, bytes32 value) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function envOr(string calldata name, bool defaultValue) external view returns (bool);
}

/// @notice Minimal Arbitrum ArbSys(0x64) mock for local Foundry EVM / fork testing.
contract MockArbSys {
    uint256 public l2BlockNumber = 128_800_000;

    function setBlockNumber(uint256 n) external {
        l2BlockNumber = n;
    }

    function arbBlockNumber() external view returns (uint256) {
        return l2BlockNumber;
    }

    function arbChainID() external pure returns (uint256) {
        return 4663;
    }
}

abstract contract TestBase {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function assertTrue(bool cond, string memory msg_) internal pure {
        require(cond, msg_);
    }

    function assertEq(uint256 a, uint256 b, string memory msg_) internal pure {
        require(a == b, msg_);
    }

    function assertGt(uint256 a, uint256 b, string memory msg_) internal pure {
        require(a > b, msg_);
    }

    function assertEq(address a, address b, string memory msg_) internal pure {
        require(a == b, msg_);
    }
}
