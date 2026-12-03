// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {IArbSys} from "./interfaces/IArbitrum.sol";
import {IMorpho, MarketParams} from "./interfaces/IMorpho.sol";
import {
    Currency,
    IERC20,
    IPoolManager,
    IStockToken,
    IUniswapV3Pool,
    IWETH,
    PoolKey,
    SwapParams
} from "./interfaces/IDexAndTokens.sol";
import {SafeTransferLib} from "./libraries/SafeTransferLib.sol";

/// @title RobinhoodArbExecutor
/// @notice Zero-capital atomic arbitrage & Morpho liquidation executor for Robinhood Chain (Chain ID 4663).
/// @dev Exploits ArbOS 61 (96KB bytecode limit, native EIP-1153 transient storage, ArbSys L2 block numbers),
///      Morpho Blue 0% flashLoan & optimistic liquidate() callbacks, and Uniswap V4 Flash Accounting.
contract RobinhoodArbExecutor {
    using SafeTransferLib for address;

    // -------------------------------------------------------------------------
    // Robinhood Chain Mainnet (Chain ID 4663) verified core addresses
    // -------------------------------------------------------------------------
    address public constant MORPHO = 0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010;
    address public constant UNI_V4_PM = 0x8366a39CC670B4001A1121B8F6A443A643e40951;
    address public constant USDG = 0x5fc5360D0400a0Fd4f2af552ADD042D716F1d168;
    address public constant WETH = 0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73;
    IArbSys public constant ARB_SYS = IArbSys(0x0000000000000000000000000000000000000064);

    uint160 internal constant MIN_SQRT_PRICE_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_PRICE_MINUS_ONE =
        1461446703485210103287273052203988822378723970341;

    // EIP-1153 transient storage slots
    uint256 private constant LOCK_SLOT = 0x52484d45565f4c4f434b; // "RHMEV_LOCK"
    uint256 private constant ACTIVE_V3_POOL_SLOT = 0x52484d45565f56335f504f4f4c;

    uint256 private constant CTX_NONE = 0;
    uint256 private constant CTX_MORPHO_FLASH = 1;
    uint256 private constant CTX_MORPHO_LIQ = 2;
    uint256 private constant CTX_V4_TRI_ARB = 3;
    uint256 private constant CTX_V4_EXIT = 4;

    uint8 private constant UNLOCK_MODE_TRI_ARB = 0;
    uint8 private constant UNLOCK_MODE_SWAP_EXACT_IN = 1;

    // -------------------------------------------------------------------------
    // Admin & Multi-EOA Operator Pool
    // -------------------------------------------------------------------------
    address public immutable owner;
    mapping(address => bool) public operators;

    // Registered PoolKeys for compact binary fallback() calldata compression
    PoolKey[] public registeredV4Pools;

    // -------------------------------------------------------------------------
    // Errors
    // -------------------------------------------------------------------------
    error Unauthorized();
    error InvalidCallbackContext(uint256 expected, uint256 actual);
    error ExpiredL2Block(uint256 current, uint256 maxBlock);
    error StockTokenPaused(address token);
    error InvalidPayload();
    error NonPositiveHopOutput(uint256 hopIndex, int128 outAmt);
    error InsufficientProfit(uint256 actual, uint256 minRequired);
    error SwapCallFailed(uint256 stepIndex);

    // -------------------------------------------------------------------------
    // Payload Types
    // -------------------------------------------------------------------------
    enum LegKind {
        V4_MULTI_HOP, // Execute 1..N hops inside Uniswap V4 PoolManager with dynamic amountIn
        V3_DIRECT,    // Execute direct swap on Uniswap V3 / Aero Slipstream / Ramses V3 pool
        RAW_CALL      // Arbitrary call (Metric ActivePool / Rialto PropAMM / UniversalRouter)
    }

    /// @notice Dynamic routing leg supporting multi-pool split execution.
    /// @dev `bps` is used in Morpho liquidation exit splits (basis points out of 10_000).
    ///      For sequential flash arb steps, `bps == 0` uses full current balance of `tokenIn`,
    ///      or `fixedAmountIn > 0` uses an explicit amount.
    struct SwapLeg {
        LegKind kind;
        uint16 bps;            // Share of seized collateral (out of 10_000) for liquidation splits
        address tokenIn;       // ERC-20 input token (use WETH even if V4 pool uses address(0) native ETH)
        address tokenOut;      // Expected ERC-20 output token
        address target;        // V3 pool (for V3_DIRECT) or router/pool (for RAW_CALL)
        bool zeroForOne;       // Direction for V3_DIRECT
        PoolKey[] v4Keys;      // 1..N PoolKeys for V4_MULTI_HOP
        bool[] v4ZeroForOnes;  // Directions for V4_MULTI_HOP
        bytes[] v4HookDatas;   // Optional per-hop hookData for V4_MULTI_HOP
        bytes rawCallData;     // Pre-encoded calldata for RAW_CALL
        bool needsApprove;     // Whether to forceApprove tokenIn -> target before RAW_CALL
    }

    struct LiquidatePayload {
        MarketParams market;
        address borrower;
        uint256 seizedAssets;  // Specify either seizedAssets OR repaidShares (the other must be 0)
        uint256 repaidShares;
        uint256 minProfit;
        uint256 maxL2Block;
        bool checkStockPause;
        SwapLeg[] exitLegs;    // Dynamic multi-pool split to convert seized collateral -> loanToken
    }

    struct V4TriArbPayload {
        PoolKey[] keys;
        bool[] zeroForOnes;
        bytes[] hookDatas;     // Optional: empty array or same length as keys
        int256 amountIn;       // Negative = ExactInput (standard V4 convention)
        Currency profitToken;  // address(0) for native ETH or ERC-20 address
        uint256 minProfit;
        uint256 maxL2Block;
    }

    struct FlashArbPayload {
        address borrowToken;
        uint256 borrowAmount;
        uint256 minProfit;
        uint256 maxL2Block;
        SwapLeg[] legs;
    }

    struct V4ExitPayload {
        PoolKey[] keys;
        bool[] zeroForOnes;
        bytes[] hookDatas;
        uint256 amountIn;
        address tokenIn;       // ERC-20 held by executor (unwrapped to ETH if hop0 currencyIn == address(0))
        address tokenOut;      // ERC-20 desired by executor (wrapped from ETH if last currencyOut == address(0))
    }

    // -------------------------------------------------------------------------
    // Modifiers & Constructor
    // -------------------------------------------------------------------------
    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyAuthorized() {
        if (msg.sender != owner && !operators[msg.sender]) revert Unauthorized();
        _;
    }

    constructor() {
        owner = msg.sender;
        // Pre-approve core settlement assets to Morpho to eliminate hot-path SSTORE
        if (USDG.code.length > 0) USDG.forceApprove(MORPHO, type(uint256).max);
        if (WETH.code.length > 0) WETH.forceApprove(MORPHO, type(uint256).max);
    }

    // -------------------------------------------------------------------------
    // Entrypoint 1: Morpho Blue Zero-Capital Native Atomic Liquidation
    // -------------------------------------------------------------------------
    function execMorphoLiquidation(LiquidatePayload calldata p)
        external
        onlyAuthorized
        returns (uint256 netProfit)
    {
        _checkL2Expiry(p.maxL2Block);
        if (p.checkStockPause && IStockToken(p.market.collateralToken).paused()) {
            revert StockTokenPaused(p.market.collateralToken);
        }

        uint256 loanBalBefore = IERC20(p.market.loanToken).balanceOf(address(this));
        uint256 colBalBefore = IERC20(p.market.collateralToken).balanceOf(address(this));

        _setLock(CTX_MORPHO_LIQ);
        IMorpho(MORPHO).liquidate(
            p.market,
            p.borrower,
            p.seizedAssets,
            p.repaidShares,
            abi.encode(p, loanBalBefore, colBalBefore)
        );
        _setLock(CTX_NONE);

        uint256 loanBalAfter = IERC20(p.market.loanToken).balanceOf(address(this));
        netProfit = loanBalAfter > loanBalBefore ? loanBalAfter - loanBalBefore : 0;
    }

    /// @notice Morpho optimistic liquidation callback: collateral is already transferred to this contract.
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != MORPHO) revert Unauthorized();
        _requireLock(CTX_MORPHO_LIQ);

        (LiquidatePayload memory p, uint256 loanBalBefore, uint256 colBalBefore) =
            abi.decode(data, (LiquidatePayload, uint256, uint256));

        // Measure exact seized collateral dynamically (immune to accrueInterest 1s drift!)
        uint256 colNow = IERC20(p.market.collateralToken).balanceOf(address(this));
        uint256 totalSeized = colNow > colBalBefore ? colNow - colBalBefore : 0;
        if (totalSeized == 0) revert InvalidPayload();

        uint256 remaining = totalSeized;
        uint256 legCount = p.exitLegs.length;
        for (uint256 i = 0; i < legCount; ++i) {
            SwapLeg memory leg = p.exitLegs[i];
            uint256 legAmt;
            if (i + 1 == legCount || leg.bps == 0) {
                legAmt = remaining;
            } else {
                legAmt = (totalSeized * leg.bps) / 10_000;
                if (legAmt > remaining) legAmt = remaining;
            }
            if (legAmt == 0) continue;
            remaining -= legAmt;
            _executeLeg(leg, legAmt, i);
        }

        uint256 loanBalAfter = IERC20(p.market.loanToken).balanceOf(address(this));
        uint256 requiredBal = loanBalBefore + repaidAssets + p.minProfit;
        if (loanBalAfter < requiredBal) {
            uint256 actualProfit =
                loanBalAfter > loanBalBefore + repaidAssets ? loanBalAfter - loanBalBefore - repaidAssets : 0;
            revert InsufficientProfit(actualProfit, p.minProfit);
        }

        _ensureMorphoAllowance(p.market.loanToken, repaidAssets);
    }

    // -------------------------------------------------------------------------
    // Entrypoint 2: Uniswap V4 Flash Accounting Multi-Hop Triangular Arb
    // -------------------------------------------------------------------------
    function execV4TriangularArb(V4TriArbPayload calldata p)
        external
        onlyAuthorized
        returns (uint256 netProfit)
    {
        _checkL2Expiry(p.maxL2Block);
        netProfit = _runV4TriArb(p);
    }

    function _runV4TriArb(V4TriArbPayload memory p) internal returns (uint256 netProfit) {
        if (p.keys.length < 2 || p.keys.length != p.zeroForOnes.length || p.amountIn >= 0) {
            revert InvalidPayload();
        }
        _setLock(CTX_V4_TRI_ARB);
        bytes memory ret =
            IPoolManager(UNI_V4_PM).unlock(abi.encode(UNLOCK_MODE_TRI_ARB, abi.encode(p)));
        _setLock(CTX_NONE);
        if (ret.length == 32) {
            netProfit = abi.decode(ret, (uint256));
        }
    }

    // -------------------------------------------------------------------------
    // Entrypoint 3: Morpho 0% FlashLoan Cross-DEX Atomic Arbitrage
    // -------------------------------------------------------------------------
    function execMorphoFlashArb(FlashArbPayload calldata p)
        external
        onlyAuthorized
        returns (uint256 netProfit)
    {
        _checkL2Expiry(p.maxL2Block);
        if (p.borrowAmount == 0 || p.legs.length == 0) revert InvalidPayload();

        uint256 balBefore = IERC20(p.borrowToken).balanceOf(address(this));
        _setLock(CTX_MORPHO_FLASH);
        IMorpho(MORPHO).flashLoan(p.borrowToken, p.borrowAmount, abi.encode(p, balBefore));
        _setLock(CTX_NONE);

        uint256 balAfter = IERC20(p.borrowToken).balanceOf(address(this));
        netProfit = balAfter > balBefore ? balAfter - balBefore : 0;
    }

    /// @notice Morpho 0% flashLoan callback.
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != MORPHO) revert Unauthorized();
        _requireLock(CTX_MORPHO_FLASH);

        (FlashArbPayload memory p, uint256 balBefore) = abi.decode(data, (FlashArbPayload, uint256));

        uint256 curAmt = assets;
        for (uint256 i = 0; i < p.legs.length; ++i) {
            SwapLeg memory leg = p.legs[i];
            if (i > 0) {
                curAmt = IERC20(leg.tokenIn).balanceOf(address(this));
            }
            _executeLeg(leg, curAmt, i);
        }

        uint256 balAfter = IERC20(p.borrowToken).balanceOf(address(this));
        uint256 requiredBal = balBefore + assets + p.minProfit;
        if (balAfter < requiredBal) {
            uint256 actualProfit = balAfter > balBefore + assets ? balAfter - balBefore - assets : 0;
            revert InsufficientProfit(actualProfit, p.minProfit);
        }

        _ensureMorphoAllowance(p.borrowToken, assets);
    }

    // -------------------------------------------------------------------------
    // Uniswap V4 PoolManager unlockCallback (Shared by TriArb & V4 Exit Legs)
    // -------------------------------------------------------------------------
    function unlockCallback(bytes calldata rawData) external returns (bytes memory) {
        if (msg.sender != UNI_V4_PM) revert Unauthorized();
        uint256 ctx = _getLock();
        (uint8 mode, bytes memory payload) = abi.decode(rawData, (uint8, bytes));

        if (mode == UNLOCK_MODE_TRI_ARB) {
            if (ctx != CTX_V4_TRI_ARB) revert InvalidCallbackContext(CTX_V4_TRI_ARB, ctx);
            uint256 profit = _handleV4TriArb(abi.decode(payload, (V4TriArbPayload)));
            return abi.encode(profit);
        }

        if (mode == UNLOCK_MODE_SWAP_EXACT_IN) {
            if (ctx != CTX_V4_EXIT) revert InvalidCallbackContext(CTX_V4_EXIT, ctx);
            _handleV4SwapExactIn(abi.decode(payload, (V4ExitPayload)));
            return "";
        }

        revert InvalidPayload();
    }

    function _handleV4TriArb(V4TriArbPayload memory p) internal returns (uint256 netProfit) {
        int256 nextAmountSpecified = p.amountIn; // negative => ExactInput
        int128 firstDeltaIn = 0;
        int128 finalOutput = 0;

        uint256 len = p.keys.length;
        for (uint256 i = 0; i < len; ++i) {
            bool zfo = p.zeroForOnes[i];
            uint160 sqrtLimit = zfo ? MIN_SQRT_PRICE_PLUS_ONE : MAX_SQRT_PRICE_MINUS_ONE;
            bytes memory hData = i < p.hookDatas.length ? p.hookDatas[i] : bytes("");

            int256 deltaPacked = IPoolManager(UNI_V4_PM).swap(
                p.keys[i],
                SwapParams({
                    zeroForOne: zfo,
                    amountSpecified: nextAmountSpecified,
                    sqrtPriceLimitX96: sqrtLimit
                }),
                hData
            );

            // BalanceDelta: upper 128 bits = amount0, lower 128 bits = amount1
            int128 delta0 = int128(deltaPacked >> 128);
            int128 delta1 = int128(deltaPacked);

            int128 inAmt = zfo ? delta0 : delta1;
            int128 outAmt = zfo ? delta1 : delta0;

            if (i == 0) {
                if (inAmt >= 0) revert InvalidPayload();
                firstDeltaIn = inAmt;
            }
            if (outAmt <= 0) revert NonPositiveHopOutput(i, outAmt);

            if (i + 1 < len) {
                nextAmountSpecified = -int256(outAmt);
            } else {
                finalOutput = outAmt;
            }
        }

        // Exact net profit on cycle currency: finalOutput (>0) + firstDeltaIn (<0)
        int256 netProfitSigned = int256(finalOutput) + int256(firstDeltaIn);
        if (netProfitSigned <= 0 || uint256(netProfitSigned) < p.minProfit) {
            uint256 actual = netProfitSigned > 0 ? uint256(netProfitSigned) : 0;
            revert InsufficientProfit(actual, p.minProfit);
        }

        netProfit = uint256(netProfitSigned);
        // Extract pure net profit only (0 intermediate ERC-20 transfers; handles native ETH & ERC-20)
        IPoolManager(UNI_V4_PM).take(p.profitToken, address(this), netProfit);
    }

    function _handleV4SwapExactIn(V4ExitPayload memory p) internal {
        uint256 len = p.keys.length;
        if (len == 0 || len != p.zeroForOnes.length || p.amountIn == 0) revert InvalidPayload();

        int256 nextAmountSpecified = -int256(p.amountIn);
        int128 firstDeltaIn = 0;
        int128 finalOut = 0;

        for (uint256 i = 0; i < len; ++i) {
            bool zfo = p.zeroForOnes[i];
            uint160 sqrtLimit = zfo ? MIN_SQRT_PRICE_PLUS_ONE : MAX_SQRT_PRICE_MINUS_ONE;
            bytes memory hData = i < p.hookDatas.length ? p.hookDatas[i] : bytes("");

            int256 deltaPacked = IPoolManager(UNI_V4_PM).swap(
                p.keys[i],
                SwapParams({
                    zeroForOne: zfo,
                    amountSpecified: nextAmountSpecified,
                    sqrtPriceLimitX96: sqrtLimit
                }),
                hData
            );

            int128 delta0 = int128(deltaPacked >> 128);
            int128 delta1 = int128(deltaPacked);
            int128 inAmt = zfo ? delta0 : delta1;
            int128 outAmt = zfo ? delta1 : delta0;

            if (i == 0) {
                if (inAmt >= 0) revert InvalidPayload();
                firstDeltaIn = inAmt;
            }
            if (outAmt <= 0) revert NonPositiveHopOutput(i, outAmt);

            if (i + 1 < len) {
                nextAmountSpecified = -int256(outAmt);
            } else {
                finalOut = outAmt;
            }
        }

        // Settle input currency owed to PoolManager
        Currency curIn = p.zeroForOnes[0] ? p.keys[0].currency0 : p.keys[0].currency1;
        uint256 oweIn = uint256(uint128(-firstDeltaIn));
        if (Currency.unwrap(curIn) == address(0)) {
            if (p.tokenIn == WETH) {
                IWETH(WETH).withdraw(oweIn);
            }
            IPoolManager(UNI_V4_PM).settle{value: oweIn}();
        } else {
            IPoolManager(UNI_V4_PM).sync(curIn);
            Currency.unwrap(curIn).safeTransfer(UNI_V4_PM, oweIn);
            IPoolManager(UNI_V4_PM).settle();
        }

        // Take final output currency
        Currency curOut = p.zeroForOnes[len - 1] ? p.keys[len - 1].currency1 : p.keys[len - 1].currency0;
        uint256 takeOut = uint256(uint128(finalOut));
        IPoolManager(UNI_V4_PM).take(curOut, address(this), takeOut);
        if (Currency.unwrap(curOut) == address(0) && p.tokenOut == WETH) {
            IWETH(WETH).deposit{value: takeOut}();
        }
    }

    // -------------------------------------------------------------------------
    // Direct Uniswap V3 / Aero Slipstream / Ramses V3 Swap Callback
    // -------------------------------------------------------------------------
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data)
        external
    {
        address expectedPool = _getActiveV3Pool();
        if (expectedPool == address(0) || msg.sender != expectedPool) revert Unauthorized();

        address tokenIn = abi.decode(data, (address));
        uint256 amountToPay = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        if (amountToPay > 0) {
            tokenIn.safeTransfer(msg.sender, amountToPay);
        }
    }

    // -------------------------------------------------------------------------
    // Internal Leg Execution Engine
    // -------------------------------------------------------------------------
    function _executeLeg(SwapLeg memory leg, uint256 amountIn, uint256 stepIndex) internal {
        if (leg.kind == LegKind.V4_MULTI_HOP) {
            uint256 prevCtx = _getLock();
            _setLock(CTX_V4_EXIT);
            V4ExitPayload memory v4p = V4ExitPayload({
                keys: leg.v4Keys,
                zeroForOnes: leg.v4ZeroForOnes,
                hookDatas: leg.v4HookDatas,
                amountIn: amountIn,
                tokenIn: leg.tokenIn,
                tokenOut: leg.tokenOut
            });
            IPoolManager(UNI_V4_PM).unlock(abi.encode(UNLOCK_MODE_SWAP_EXACT_IN, abi.encode(v4p)));
            _setLock(prevCtx);
            return;
        }

        if (leg.kind == LegKind.V3_DIRECT) {
            uint160 sqrtLimit = leg.zeroForOne ? MIN_SQRT_PRICE_PLUS_ONE : MAX_SQRT_PRICE_MINUS_ONE;
            _setActiveV3Pool(leg.target);
            IUniswapV3Pool(leg.target).swap(
                address(this),
                leg.zeroForOne,
                int256(amountIn),
                sqrtLimit,
                abi.encode(leg.tokenIn)
            );
            _setActiveV3Pool(address(0));
            return;
        }

        if (leg.kind == LegKind.RAW_CALL) {
            if (leg.needsApprove && leg.tokenIn != address(0)) {
                leg.tokenIn.forceApprove(leg.target, type(uint256).max);
            }
            (bool ok,) = leg.target.call(leg.rawCallData);
            if (!ok) revert SwapCallFailed(stepIndex);
            return;
        }

        revert InvalidPayload();
    }

    // -------------------------------------------------------------------------
    // Compact Binary Fallback Dispatcher (60%-75% lower L1 Blob calldata bytes)
    //
    // Layout for cmd = 0x01 (V4 N-hop Triangular Arb using registeredV4Pools):
    //   [0]      uint8   cmd = 0x01
    //   [1]      uint8   nHops (2..4)
    //   [2]      uint8   dirMask (bit i = zeroForOne for hop i)
    //   [3..7]   uint32  maxL2BlockOffset (offset from 0, or uint64 below) -> use uint64!
    //   [3..11]  uint64  maxL2Block
    //   [11..27] uint128 amountInAbs (positive magnitude; negated inside)
    //   [27..43] uint128 minProfit
    //   [43..43+2*nHops] uint16[nHops] registeredV4Pools indices
    // Total for 3-hop arb: 49 bytes (vs ~600+ bytes standard ABI!)
    // -------------------------------------------------------------------------
    fallback() external payable onlyAuthorized {
        if (msg.data.length < 45) revert InvalidPayload();
        uint8 cmd = uint8(msg.data[0]);
        if (cmd != 0x01) revert InvalidPayload();

        uint8 nHops = uint8(msg.data[1]);
        if (nHops < 2 || nHops > 4 || msg.data.length != 43 + uint256(nHops) * 2) {
            revert InvalidPayload();
        }

        uint8 dirMask = uint8(msg.data[2]);
        uint64 maxL2Block = uint64(bytes8(msg.data[3:11]));
        uint128 amountInAbs = uint128(bytes16(msg.data[11:27]));
        uint128 minProfit = uint128(bytes16(msg.data[27:43]));

        _checkL2Expiry(uint256(maxL2Block));

        PoolKey[] memory keys = new PoolKey[](nHops);
        bool[] memory zfos = new bool[](nHops);
        for (uint256 i = 0; i < nHops; ++i) {
            uint256 off = 43 + i * 2;
            uint16 idx = uint16(bytes2(msg.data[off:off + 2]));
            keys[i] = registeredV4Pools[idx];
            zfos[i] = ((dirMask >> i) & 1) == 1;
        }

        Currency profitToken = zfos[0] ? keys[0].currency0 : keys[0].currency1;
        V4TriArbPayload memory p = V4TriArbPayload({
            keys: keys,
            zeroForOnes: zfos,
            hookDatas: new bytes[](0),
            amountIn: -int256(uint256(amountInAbs)),
            profitToken: profitToken,
            minProfit: uint256(minProfit),
            maxL2Block: uint256(maxL2Block)
        });
        _runV4TriArb(p);
    }

    // -------------------------------------------------------------------------
    // Admin & Governance Utilities
    // -------------------------------------------------------------------------
    function setOperator(address operator, bool enabled) external onlyOwner {
        operators[operator] = enabled;
    }

    function registerV4Pool(PoolKey calldata key) external onlyOwner returns (uint16 index) {
        index = uint16(registeredV4Pools.length);
        registeredV4Pools.push(key);
    }

    function batchApprove(address token, address[] calldata spenders) external onlyOwner {
        for (uint256 i = 0; i < spenders.length; ++i) {
            token.forceApprove(spenders[i], type(uint256).max);
        }
    }

    function withdraw(address token, uint256 amount, address to) external onlyOwner {
        if (token == address(0)) {
            to.safeTransferETH(amount);
        } else {
            token.safeTransfer(to, amount);
        }
    }

    // -------------------------------------------------------------------------
    // Internal Helpers (ArbSys + EIP-1153 Transient Storage)
    // -------------------------------------------------------------------------
    function _checkL2Expiry(uint256 maxL2Block) internal view {
        if (maxL2Block == 0) return;
        uint256 currentL2Block = ARB_SYS.arbBlockNumber();
        if (currentL2Block > maxL2Block) revert ExpiredL2Block(currentL2Block, maxL2Block);
    }

    function _ensureMorphoAllowance(address token, uint256 required) internal {
        if (IERC20(token).allowance(address(this), MORPHO) < required) {
            token.forceApprove(MORPHO, type(uint256).max);
        }
    }

    function _setLock(uint256 ctx) internal {
        assembly ("memory-safe") {
            tstore(LOCK_SLOT, ctx)
        }
    }

    function _getLock() internal view returns (uint256 ctx) {
        assembly ("memory-safe") {
            ctx := tload(LOCK_SLOT)
        }
    }

    function _requireLock(uint256 expected) internal view {
        uint256 actual = _getLock();
        if (actual != expected) revert InvalidCallbackContext(expected, actual);
    }

    function _setActiveV3Pool(address pool) internal {
        assembly ("memory-safe") {
            tstore(ACTIVE_V3_POOL_SLOT, pool)
        }
    }

    function _getActiveV3Pool() internal view returns (address pool) {
        assembly ("memory-safe") {
            pool := tload(ACTIVE_V3_POOL_SLOT)
        }
    }

    receive() external payable {}
}
