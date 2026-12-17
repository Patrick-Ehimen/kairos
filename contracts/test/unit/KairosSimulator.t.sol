// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {ExecutorTestBase} from "test/utils/ExecutorTestBase.sol";

import {KairosSimulator} from "src/simulation/KairosSimulator.sol";
import {KairosErrors as Err} from "src/libraries/KairosErrors.sol";
import {AmmKind, Protocol, SwapStep} from "src/libraries/KairosTypes.sol";

/// @notice The simulator is never deployed: off-chain code sends its init code as an
///         `eth_call` and reads the constructor's return data. Here `new` does the
///         same, and the "runtime code" it leaves behind is that return data.
contract KairosSimulatorTest is ExecutorTestBase {
    struct Outcome {
        bool success;
        uint256 profit;
        uint256 gasUsed;
        bytes revertData;
    }

    function _simulate(SwapStep[] memory steps, uint256 amount) internal returns (Outcome memory o) {
        uint16[] memory ids = new uint16[](2);
        Protocol[] memory entries = new Protocol[](2);
        (ids[0], entries[0]) =
        (UNI_V2, Protocol({kind: AmmKind.ConstantProduct, router: address(0), enabled: true}));
        (ids[1], entries[1]) =
        (UNI_V3, Protocol({kind: AmmKind.ConcentratedLiquidity, router: address(0), enabled: true}));

        address sim = address(new KairosSimulator(address(aave), ids, entries, steps, address(weth), amount));
        (o.success, o.profit, o.gasUsed, o.revertData) = abi.decode(sim.code, (bool, uint256, uint256, bytes));
    }

    function test_ProfitableRouteReportsProfitAndGas() public {
        uint256 expected = _expectedProfit(BORROW);

        Outcome memory o = _simulate(_route(), BORROW);

        assertTrue(o.success, "success");
        assertEq(o.profit, expected, "profit");
        assertGt(o.gasUsed, 50_000, "gas");
        assertEq(o.revertData.length, 0, "no revert data");
    }

    function test_LosingRouteReportsTheRevert() public {
        // The canonical route backwards: buy WETH dear on V2, sell it cheap on V3.
        SwapStep[] memory steps =
            _pair(_step(UNI_V3, address(v3), address(usd)), _v2Step(address(v2), address(weth), V2_FEE));

        Outcome memory o = _simulate(steps, BORROW);

        assertFalse(o.success, "success");
        assertEq(o.profit, 0, "profit");
        assertEq(bytes4(o.revertData), Err.InsufficientProfit.selector, "reason");
    }

    function test_RouteTradesAgainstTheRealVenues() public {
        uint256 v2Weth = weth.balanceOf(address(v2));
        _simulate(_route(), BORROW);
        // The executor is fresh, but the venues and the lender are the ones the
        // world already has: that is what makes the result meaningful.
        assertEq(weth.balanceOf(address(v2)), v2Weth + BORROW, "V2 received the loan");
    }
}
