use alloy::sol;

sol! {
    #[derive(Debug, PartialEq, Eq)]
    struct MarketParams {
        address loanToken;
        address collateralToken;
        address oracle;
        address irm;
        uint256 lltv;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Market {
        uint128 totalSupplyAssets;
        uint128 totalSupplyShares;
        uint128 totalBorrowAssets;
        uint128 totalBorrowShares;
        uint128 lastUpdate;
        uint128 fee;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Position {
        uint256 supplyShares;
        uint128 borrowShares;
        uint128 collateral;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct PoolKey {
        address currency0;
        address currency1;
        uint24 fee;
        int24 tickSpacing;
        address hooks;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct SwapLeg {
        uint8 kind;
        uint16 bps;
        address tokenIn;
        address tokenOut;
        address target;
        bool zeroForOne;
        PoolKey[] v4Keys;
        bool[] v4ZeroForOnes;
        bytes[] v4HookDatas;
        bytes rawCallData;
        bool needsApprove;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct LiquidatePayload {
        MarketParams market;
        address borrower;
        uint256 seizedAssets;
        uint256 repaidShares;
        uint256 minProfit;
        uint256 maxL2Block;
        bool checkStockPause;
        SwapLeg[] exitLegs;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct V4TriArbPayload {
        PoolKey[] keys;
        bool[] zeroForOnes;
        bytes[] hookDatas;
        int256 amountIn;
        address profitToken;
        uint256 minProfit;
        uint256 maxL2Block;
    }

    interface IMorphoView {
        function market(bytes32 id) external view returns (Market memory);
        function position(bytes32 id, address user) external view returns (Position memory);
    }

    interface IMorphoIrm {
        function borrowRateView(MarketParams memory marketParams, Market memory market)
            external
            view
            returns (uint256);
    }

    interface IMorphoOracle {
        function price() external view returns (uint256);
    }

    interface IStockTokenView {
        function paused() external view returns (bool);
        function oraclePaused() external view returns (bool);
        function uiMultiplier() external view returns (uint256);
    }

    interface IRobinhoodArbExecutor {
        function execMorphoLiquidation(LiquidatePayload calldata p) external returns (uint256 netProfit);
        function execV4TriangularArb(V4TriArbPayload calldata p) external returns (uint256 netProfit);
    }
}
