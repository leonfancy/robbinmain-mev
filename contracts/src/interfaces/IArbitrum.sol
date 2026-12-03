// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

interface IArbSys {
    function arbBlockNumber() external view returns (uint256);
    function arbChainID() external view returns (uint256);
}

interface IArbGasInfo {
    function getMinimumGasPrice() external view returns (uint256);
    function getL1BaseFeeEstimate() external view returns (uint256);
    function getPricesInWei()
        external
        view
        returns (
            uint256 perL2Tx,
            uint256 perL1CalldataUnit,
            uint256 perStorageAllocation,
            uint256 perArbGasBase,
            uint256 perArbGasCongestion,
            uint256 perArbGasTotal
        );
}

interface IArbAddressTable {
    function register(address addr) external returns (uint256);
    function lookup(address addr) external view returns (uint256);
    function lookupIndex(uint256 index) external view returns (address);
}
