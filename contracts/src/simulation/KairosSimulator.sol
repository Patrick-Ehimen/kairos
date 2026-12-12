// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";

import {KairosExecutorL2} from "../KairosExecutorL2.sol";
import {Protocol, SwapStep} from "../libraries/KairosTypes.sol";

/// @title  KairosSimulator
/// @notice Off-chain only: never deployed. Runs one route through a fresh
///         `KairosExecutorL2` against live chain state, inside a single `eth_call`.
/// @dev    Sent as the init code of an `eth_call` with no `to`. The constructor
///         deploys an executor it owns, registers exactly the protocols the route
///         uses, calls `executeArb` with a profit floor of 1, and returns the outcome
///         as the "runtime code" of the contract being created, which is what the
///         node hands back as the call's result:
///
///             abi.encode(bool success, uint256 profit, uint256 gasUsed, bytes revertData)
///
///         This needs neither a deployed executor nor state overrides, so it works
///         on any node with plain `eth_call`, at the cost of one call.
///
///         `profit` is what reached the owner (this contract), in raw units of
///         `flashloanToken`. `gasUsed` is the execution gas of the `executeArb` call
///         only; intrinsic and calldata gas are the caller's to add. Storage the
///         constructor just wrote (registry, operator, pause flag) is warm here but
///         cold in a real transaction, which the caller corrects for as well.
contract KairosSimulator {
    constructor(
        address aavePool,
        uint16[] memory ids,
        Protocol[] memory protocols,
        SwapStep[] memory steps,
        address flashloanToken,
        uint256 flashloanAmount
    ) {
        KairosExecutorL2 executor = new KairosExecutorL2(address(this), aavePool, ids, protocols);

        uint256 before = IERC20(flashloanToken).balanceOf(address(this));
        bool success;
        bytes memory revertData;
        uint256 gasStart = gasleft();
        try executor.executeArb(steps, flashloanToken, flashloanAmount, 1, block.timestamp) {
            success = true;
        } catch (bytes memory reason) {
            revertData = reason;
        }
        uint256 gasUsed = gasStart - gasleft();
        uint256 profit = IERC20(flashloanToken).balanceOf(address(this)) - before;

        bytes memory result = abi.encode(success, profit, gasUsed, revertData);
        assembly ("memory-safe") {
            return(add(result, 0x20), mload(result))
        }
    }
}
