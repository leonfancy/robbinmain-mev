// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

/// @notice Gas-optimized ERC-20 & native ETH safe transfer helpers handling non-standard return values.
library SafeTransferLib {
    error TransferFailed();
    error ApproveFailed();
    error ETHTransferFailed();

    function safeTransfer(address token, address to, uint256 amount) internal {
        bool success;
        assembly ("memory-safe") {
            let ptr := mload(0x40)
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4), and(to, 0xffffffffffffffffffffffffffffffffffffffff))
            mstore(add(ptr, 36), amount)
            success := call(gas(), token, 0, ptr, 68, 0x00, 0x20)
            if success {
                switch returndatasize()
                case 0 { success := gt(extcodesize(token), 0) }
                default { success := and(gt(returndatasize(), 31), eq(mload(0x00), 1)) }
            }
        }
        if (!success) revert TransferFailed();
    }

    function forceApprove(address token, address spender, uint256 amount) internal {
        bool success;
        assembly ("memory-safe") {
            let ptr := mload(0x40)
            mstore(ptr, 0x095ea7b300000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 4), and(spender, 0xffffffffffffffffffffffffffffffffffffffff))
            mstore(add(ptr, 36), amount)
            success := call(gas(), token, 0, ptr, 68, 0x00, 0x20)
            if success {
                switch returndatasize()
                case 0 { success := gt(extcodesize(token), 0) }
                default { success := and(gt(returndatasize(), 31), eq(mload(0x00), 1)) }
            }
            // Retry with approve(0) then approve(amount) for USDT-like tokens
            if iszero(success) {
                mstore(add(ptr, 36), 0)
                let resetOk := call(gas(), token, 0, ptr, 68, 0x00, 0x20)
                if resetOk {
                    mstore(add(ptr, 36), amount)
                    success := call(gas(), token, 0, ptr, 68, 0x00, 0x20)
                    if success {
                        switch returndatasize()
                        case 0 { success := gt(extcodesize(token), 0) }
                        default { success := and(gt(returndatasize(), 31), eq(mload(0x00), 1)) }
                    }
                }
            }
        }
        if (!success) revert ApproveFailed();
    }

    function safeTransferETH(address to, uint256 amount) internal {
        bool success;
        assembly ("memory-safe") {
            success := call(gas(), to, amount, 0, 0, 0, 0)
        }
        if (!success) revert ETHTransferFailed();
    }
}
