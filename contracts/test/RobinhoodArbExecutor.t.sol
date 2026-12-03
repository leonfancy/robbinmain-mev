// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {TestBase, MockArbSys} from "./TestBase.sol";
import {RobinhoodArbExecutor} from "../src/RobinhoodArbExecutor.sol";
import {IMorpho, Market, MarketParams, Position} from "../src/interfaces/IMorpho.sol";
import {
    Currency,
    IERC20,
    IPoolManager,
    IUniswapV3Pool,
    PoolKey,
    SwapParams
} from "../src/interfaces/IDexAndTokens.sol";

/// @notice Unit tests (zero network) for security, transient locks, expiry, and access control.
contract RobinhoodArbExecutorUnitTest is TestBase {
    address internal constant ARB_SYS_ADDR = 0x0000000000000000000000000000000000000064;
    address internal constant ATTACKER = address(0xBEEF);
    address internal constant HOT_OP = address(0xCAFE);

    RobinhoodArbExecutor internal exec;

    function setUp() public {
        MockArbSys mockSys = new MockArbSys();
        vm.etch(ARB_SYS_ADDR, address(mockSys).code);
        MockArbSys(ARB_SYS_ADDR).setBlockNumber(128_800_000);
        exec = new RobinhoodArbExecutor();
    }

    function test_OwnerAndOperatorAccessControl() public {
        assertEq(exec.owner(), address(this), "owner mismatch");
        exec.setOperator(HOT_OP, true);
        assertTrue(exec.operators(HOT_OP), "operator not enabled");

        // Non-owner operator cannot withdraw or add another operator
        vm.prank(HOT_OP);
        vm.expectRevert(RobinhoodArbExecutor.Unauthorized.selector);
        exec.setOperator(ATTACKER, true);

        vm.prank(HOT_OP);
        vm.expectRevert(RobinhoodArbExecutor.Unauthorized.selector);
        exec.withdraw(address(0), 0, HOT_OP);

        // Random attacker cannot call execution entrypoints
        RobinhoodArbExecutor.V4TriArbPayload memory emptyP;
        vm.prank(ATTACKER);
        vm.expectRevert(RobinhoodArbExecutor.Unauthorized.selector);
        exec.execV4TriangularArb(emptyP);
    }

    function test_ExpiredL2BlockRevertsEarly() public {
        uint256 cur = MockArbSys(ARB_SYS_ADDR).arbBlockNumber();
        RobinhoodArbExecutor.V4TriArbPayload memory p;
        p.maxL2Block = cur - 1;
        vm.expectRevert(
            abi.encodeWithSelector(RobinhoodArbExecutor.ExpiredL2Block.selector, cur, cur - 1)
        );
        exec.execV4TriangularArb(p);
    }

    function test_CallbacksRejectUnauthorizedAndMissingTransientLock() public {
        address morpho = exec.MORPHO();
        address v4pm = exec.UNI_V4_PM();
        address usdg = exec.USDG();

        // Direct call from attacker to onMorphoLiquidate -> Unauthorized
        vm.prank(ATTACKER);
        vm.expectRevert(RobinhoodArbExecutor.Unauthorized.selector);
        exec.onMorphoLiquidate(100, "");

        // Even if MORPHO address itself calls onMorphoLiquidate without transient lock -> InvalidCallbackContext
        vm.prank(morpho);
        vm.expectRevert(
            abi.encodeWithSelector(RobinhoodArbExecutor.InvalidCallbackContext.selector, 2, 0)
        );
        exec.onMorphoLiquidate(100, "");

        // Direct call from MORPHO to onMorphoFlashLoan without transient lock -> InvalidCallbackContext
        vm.prank(morpho);
        vm.expectRevert(
            abi.encodeWithSelector(RobinhoodArbExecutor.InvalidCallbackContext.selector, 1, 0)
        );
        exec.onMorphoFlashLoan(100, "");

        // Direct call from UNI_V4_PM to unlockCallback without transient lock -> InvalidCallbackContext
        bytes memory unlockArg = abi.encode(uint8(0), bytes(""));
        vm.prank(v4pm);
        vm.expectRevert(
            abi.encodeWithSelector(RobinhoodArbExecutor.InvalidCallbackContext.selector, 3, 0)
        );
        exec.unlockCallback(unlockArg);

        // Direct call to uniswapV3SwapCallback without ACTIVE_V3_POOL_SLOT -> Unauthorized
        bytes memory cbData = abi.encode(usdg);
        vm.prank(ATTACKER);
        vm.expectRevert(RobinhoodArbExecutor.Unauthorized.selector);
        exec.uniswapV3SwapCallback(100, 0, cbData);
    }

    function test_CompactFallbackRejectsMalformedData() public {
        (bool ok,) = address(exec).call(hex"0102");
        assertTrue(!ok, "short calldata must revert");

        vm.prank(ATTACKER);
        (bool ok2,) = address(exec).call(new bytes(49));
        assertTrue(!ok2, "unauthorized fallback must revert");
    }
}

/// @notice Helper that pushes a Uniswap V4 pool out of equilibrium in fork tests to simulate live mispricing.
contract V4PoolSkewer {
    IPoolManager public immutable pm;

    constructor(address _pm) {
        pm = IPoolManager(_pm);
    }

    function skewPool(PoolKey calldata key, bool zeroForOne, uint256 amountIn) external {
        pm.unlock(abi.encode(key, zeroForOne, amountIn));
    }

    function unlockCallback(bytes calldata raw) external returns (bytes memory) {
        require(msg.sender == address(pm), "only pm");
        (PoolKey memory key, bool zfo, uint256 amountIn) =
            abi.decode(raw, (PoolKey, bool, uint256));
        int256 delta = pm.swap(
            key,
            SwapParams({
                zeroForOne: zfo,
                amountSpecified: -int256(amountIn),
                sqrtPriceLimitX96: zfo ? 4295128740 : 1461446703485210103287273052203988822378723970341
            }),
            ""
        );
        int128 d0 = int128(delta >> 128);
        int128 d1 = int128(delta);
        if (d0 < 0) {
            pm.sync(key.currency0);
            IERC20(Currency.unwrap(key.currency0)).transfer(address(pm), uint256(uint128(-d0)));
            pm.settle();
        }
        if (d1 < 0) {
            pm.sync(key.currency1);
            IERC20(Currency.unwrap(key.currency1)).transfer(address(pm), uint256(uint128(-d1)));
            pm.settle();
        }
        if (d0 > 0) pm.take(key.currency0, address(this), uint256(uint128(d0)));
        if (d1 > 0) pm.take(key.currency1, address(this), uint256(uint128(d1)));
        return "";
    }
}

/// @notice End-to-end Robinhood Chain Mainnet (Chain ID 4663) Fork tests.
/// @dev Run with: forge test --match-contract RobinhoodMainnetForkTest --fork-url robinhood -vv
contract RobinhoodMainnetForkTest is TestBase {
    address internal constant ARB_SYS_ADDR = 0x0000000000000000000000000000000000000064;

    // Verified Chain 4663 addresses from Phase 0 recon
    address internal constant MORPHO = 0x9D53d5E3bd5E8d4Cbfa6DB1ca238AEA02E651010;
    address internal constant UNI_V4_PM = 0x8366a39CC670B4001A1121B8F6A443A643e40951;
    address internal constant USDG = 0x5fc5360D0400a0Fd4f2af552ADD042D716F1d168;
    address internal constant WETH = 0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73;
    address internal constant SPY = 0x117cc2133c37B721F49dE2A7a74833232B3B4C0C;
    address internal constant NVDA = 0xd0601CE157Db5bdC3162BbaC2a2C8aF5320D9EEC;

    // Verified Uniswap V3 pools on Chain 4663
    address internal constant V3_USDG_WETH_1BP = 0x52e65B17fB6E5BA00Ed806f37Afcd2DaA50271Ca;
    address internal constant V3_NVDA_USDG_5BP = 0xd4EB21209C4D6093f80B5b84f5C45cc093EA14a3;
    address internal constant AERO_NVDA_USDG = 0xA1513DA56f71b83D98124D645828A14a191b8010;

    // Verified Morpho WETH/USDG 86% LLTV & NVDA/USDG 62.5% LLTV market IDs on Chain 4663
    bytes32 internal constant MORPHO_WETH_USDG_ID =
        0x127353ba63e08f74d8e9ce8a1c2b41b5f89c7167135b1c09fbed34a71b4cb06b;
    bytes32 internal constant MORPHO_NVDA_USDG_ID =
        0x8b16891f032a93b771347c9cb470a780e6699dd701553d3402aa3cdba6189c3e;

    RobinhoodArbExecutor internal exec;
    bool internal isFork;

    function setUp() public {
        // Only activate fork tests when --fork-url is supplied (checked via code at MORPHO)
        isFork = MORPHO.code.length > 0;
        if (!isFork) return;

        MockArbSys mockSys = new MockArbSys();
        vm.etch(ARB_SYS_ADDR, address(mockSys).code);
        MockArbSys(ARB_SYS_ADDR).setBlockNumber(129_000_000);
        exec = new RobinhoodArbExecutor();
    }

    function _spyUsdgKey() internal pure returns (PoolKey memory) {
        return PoolKey({
            currency0: Currency.wrap(SPY),
            currency1: Currency.wrap(USDG),
            fee: 500,
            tickSpacing: 5,
            hooks: address(0)
        });
    }

    function _spyNvdaKey() internal pure returns (PoolKey memory) {
        return PoolKey({
            currency0: Currency.wrap(SPY),
            currency1: Currency.wrap(NVDA),
            fee: 250,
            tickSpacing: 3,
            hooks: address(0)
        });
    }

    function _ethUsdgDynamicHookKey() internal pure returns (PoolKey memory) {
        return PoolKey({
            currency0: Currency.wrap(address(0)),
            currency1: Currency.wrap(USDG),
            fee: 8388608, // LPFeeLibrary.DYNAMIC_FEE_FLAG
            tickSpacing: 1,
            hooks: 0x987E330F00B79864a07FE81dFaC344D0078ABCC0
        });
    }

    function _ethNvdaKey() internal pure returns (PoolKey memory) {
        return PoolKey({
            currency0: Currency.wrap(address(0)),
            currency1: Currency.wrap(NVDA),
            fee: 500,
            tickSpacing: 10,
            hooks: address(0)
        });
    }

    /// @notice Mainnet Fork Test: 4-hop Uniswap V4 Flash Accounting (USDG -> ETH [Dynamic Hook] -> NVDA -> SPY -> USDG)
    ///         executed with ZERO initial funds via the 51-byte compact binary fallback()!
    function test_Fork_V4TriangularArb_AndCompactFallback() public {
        if (!isFork) return;

        // 1. Skew the real SPY/NVDA V4 pool by pushing 30 SPY (~$18k) in so SPY gets cheap vs NVDA
        V4PoolSkewer skewer = new V4PoolSkewer(UNI_V4_PM);
        address spyWhale = 0xDDCBBa3666f578E3F09516f21Ff85BFee859AB5e;
        uint256 skewAmt = 30e18;
        uint256 whaleBal = IERC20(SPY).balanceOf(spyWhale);
        if (whaleBal < skewAmt) skewAmt = whaleBal / 2;
        assertGt(skewAmt, 1e18, "whale SPY balance too small");

        vm.prank(spyWhale);
        IERC20(SPY).transfer(address(skewer), skewAmt);
        skewer.skewPool(_spyNvdaKey(), true, skewAmt);

        // 4-hop cycle entirely inside UNI_V4_PM with ZERO intermediate transfers (including native ETH & Dynamic Hook!):
        // Hop 0: ETH/USDG (c0=ETH,  c1=USDG, dynamic hook 0x987e33...), zfo=false (USDG -> ETH)
        // Hop 1: ETH/NVDA (c0=ETH,  c1=NVDA),                          zfo=true  (ETH  -> NVDA)
        // Hop 2: SPY/NVDA (c0=SPY,  c1=NVDA),                          zfo=false (NVDA -> SPY)
        // Hop 3: SPY/USDG (c0=SPY,  c1=USDG),                          zfo=true  (SPY  -> USDG)
        PoolKey[] memory keys = new PoolKey[](4);
        keys[0] = _ethUsdgDynamicHookKey();
        keys[1] = _ethNvdaKey();
        keys[2] = _spyNvdaKey();
        keys[3] = _spyUsdgKey();

        uint16 idx0 = exec.registerV4Pool(keys[0]);
        uint16 idx1 = exec.registerV4Pool(keys[1]);
        uint16 idx2 = exec.registerV4Pool(keys[2]);
        uint16 idx3 = exec.registerV4Pool(keys[3]);

        uint256 usdgBefore = IERC20(USDG).balanceOf(address(exec));
        assertEq(usdgBefore, 0, "executor must start with ZERO capital");

        // dirMask: hop0=0 (false), hop1=1 (true), hop2=0 (false), hop3=1 (true) -> 0b1010 = 10
        uint8 dirMask = (0 << 0) | (1 << 1) | (0 << 2) | (1 << 3);
        bytes memory compactCalldata = abi.encodePacked(
            uint8(0x01),             // cmd = V4 Multi-Hop Arb
            uint8(4),                // nHops = 4
            dirMask,                 // dirMask = 0b1010
            uint64(200_000_000),     // maxL2Block
            uint128(1_500e6),        // $1,500 USDG virtual flash accounting input
            uint128(1e6),            // minProfit >= $1 USDG
            idx0,
            idx1,
            idx2,
            idx3
        );
        assertEq(compactCalldata.length, 51, "compact 4-hop calldata must be 51 bytes");

        (bool ok,) = address(exec).call(compactCalldata);
        assertTrue(ok, "compact 4-hop V4 Flash Accounting arb failed");

        uint256 usdgAfter = IERC20(USDG).balanceOf(address(exec));
        assertGt(usdgAfter, 1e6, "must capture > $1 USDG net profit with zero capital");
    }

    /// @notice Mainnet Fork Test: Zero-Capital Morpho Blue Native Atomic Liquidation
    ///         with dynamic multi-pool split across Uniswap V3 + Uniswap V4!
    function test_Fork_MorphoZeroCapitalMultiPoolLiquidation() public {
        if (!isFork) return;

        // Fetch verified live NVDA/USDG 62.5% LLTV market params directly from Morpho Blue on Chain 4663
        MarketParams memory mp = IMorpho(MORPHO).idToMarketParams(MORPHO_NVDA_USDG_ID);
        assertEq(mp.loanToken, USDG, "NVDA/USDG loanToken mismatch");
        assertEq(mp.collateralToken, NVDA, "NVDA/USDG collateralToken mismatch");
        _runLiquidationScenario(mp);
    }

    function _runLiquidationScenario(MarketParams memory mp) internal {
        // Verify market has live supply & oracle
        address oracle = mp.oracle;
        (bool okP, bytes memory pBytes) = oracle.staticcall(abi.encodeWithSignature("price()"));
        assertTrue(okP && pBytes.length == 32, "oracle price() failed");
        uint256 livePrice = abi.decode(pBytes, (uint256));
        assertGt(livePrice, 0, "zero oracle price");

        // Create a real borrower with NVDA collateral and borrow USDG at 60% LTV, then drop oracle 20%
        address borrower = address(0x1337BEEF);
        address nvdaWhale = V3_NVDA_USDG_5BP;
        uint256 colAmt = 20e18; // 20 NVDA
        vm.prank(nvdaWhale);
        IERC20(NVDA).transfer(borrower, colAmt);

        vm.startPrank(borrower);
        IERC20(NVDA).approve(MORPHO, type(uint256).max);
        // supplyCollateral(MarketParams, uint256, address, bytes)
        (bool okSup,) = MORPHO.call(
            abi.encodeWithSignature(
                "supplyCollateral((address,address,address,address,uint256),uint256,address,bytes)",
                mp,
                colAmt,
                borrower,
                ""
            )
        );
        assertTrue(okSup, "supplyCollateral failed");

        // Compute ~60% LTV borrow in USDG (oracle price is 1e36 scaled)
        uint256 colValueInLoan = (colAmt * livePrice) / 1e36;
        uint256 borrowAmt = (colValueInLoan * 60) / 100;
        (bool okBor,) = MORPHO.call(
            abi.encodeWithSignature(
                "borrow((address,address,address,address,uint256),uint256,uint256,address,address)",
                mp,
                borrowAmt,
                0,
                borrower,
                borrower
            )
        );
        assertTrue(okBor, "borrow failed");
        vm.stopPrank();

        // Mock a 15% weekend oracle gap down so borrower HF drops < 1.0!
        uint256 crashedPrice = (livePrice * 85) / 100;
        vm.mockCall(oracle, abi.encodeWithSignature("price()"), abi.encode(crashedPrice));

        // Build 2-leg dynamic multi-pool split:
        //   50% -> Uni V4 2-hop exit (NVDA -> SPY -> USDG using 100% real verified V4 pools!)
        //   50% -> Uni V3 direct exit (NVDA -> USDG via real V3_NVDA_USDG_5BP!)
        RobinhoodArbExecutor.SwapLeg[] memory legs = new RobinhoodArbExecutor.SwapLeg[](2);

        PoolKey[] memory v4k = new PoolKey[](2);
        v4k[0] = _spyNvdaKey(); // c0=SPY, c1=NVDA -> zfo=false (NVDA -> SPY)
        v4k[1] = _spyUsdgKey(); // c0=SPY, c1=USDG -> zfo=true  (SPY  -> USDG)
        bool[] memory v4z = new bool[](2);
        v4z[0] = false;
        v4z[1] = true;

        legs[0] = RobinhoodArbExecutor.SwapLeg({
            kind: RobinhoodArbExecutor.LegKind.V4_MULTI_HOP,
            bps: 5000,
            tokenIn: NVDA,
            tokenOut: USDG,
            target: address(0),
            zeroForOne: false,
            v4Keys: v4k,
            v4ZeroForOnes: v4z,
            v4HookDatas: new bytes[](0),
            rawCallData: "",
            needsApprove: false
        });

        bool v3Zfo = IUniswapV3Pool(V3_NVDA_USDG_5BP).token0() == NVDA;
        legs[1] = RobinhoodArbExecutor.SwapLeg({
            kind: RobinhoodArbExecutor.LegKind.V3_DIRECT,
            bps: 5000,
            tokenIn: NVDA,
            tokenOut: USDG,
            target: V3_NVDA_USDG_5BP,
            zeroForOne: v3Zfo,
            v4Keys: new PoolKey[](0),
            v4ZeroForOnes: new bool[](0),
            v4HookDatas: new bytes[](0),
            rawCallData: "",
            needsApprove: false
        });

        // Liquidate 10 NVDA with ZERO initial capital on executor!
        uint256 usdgBefore = IERC20(USDG).balanceOf(address(exec));
        assertEq(usdgBefore, 0, "executor must start with ZERO capital");

        RobinhoodArbExecutor.LiquidatePayload memory lp = RobinhoodArbExecutor.LiquidatePayload({
            market: mp,
            borrower: borrower,
            seizedAssets: 10e18,
            repaidShares: 0,
            minProfit: 10e6, // >= $10 USDG net profit
            maxL2Block: 200_000_000,
            checkStockPause: true,
            exitLegs: legs
        });

        exec.execMorphoLiquidation(lp);

        uint256 usdgAfter = IERC20(USDG).balanceOf(address(exec));
        assertGt(usdgAfter, 10e6, "must capture > $10 USDG net profit from Morpho liquidation");
    }
}
