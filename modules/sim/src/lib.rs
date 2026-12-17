//! Simulation of routes against live chain state.
//!
//! The detector's profit figures are estimates from cached pool state and
//! off-chain math. A [`Simulator`] checks them by running the route through
//! the real executor code against the real venues and lender, in one
//! `eth_call`:
//!
//! - The call carries the init code of `KairosSimulator`
//!   (`contracts/src/simulation/`), with no `to`. Its constructor deploys a
//!   fresh `KairosExecutorL2`, registers the protocols the route uses, calls
//!   `executeArb` and returns the outcome as the call's result.
//! - Nothing is deployed and no state is overridden, so any node that serves
//!   `eth_call` works, and one simulation costs one call.
//!
//! The init code is embedded from `artifacts/KairosSimulator.bin`, written by
//! `scripts/export_sim_artifact.sh`; CI checks that it matches the Solidity.
//!
//! # Gas
//!
//! The simulator measures the execution gas of `executeArb` itself. To that
//! [`transaction_gas`] adds what a real transaction also pays: intrinsic and
//! calldata gas, and the cold-storage surcharge on executor slots that the
//! simulation reads warm because its constructor just wrote them.

mod gas;
mod route;

use std::sync::OnceLock;

use alloy::eips::BlockId;
use alloy::network::TransactionBuilder;
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::Provider;
use alloy::rpc::types::TransactionRequest;
use alloy::sol_types::{GenericContractError, SolCall, SolInterface};
use kairos_core::executor::{execute_arb_calldata, worst_case_unsigned_tx_size};
use kairos_core::{ChainProfile, KairosError, Result, SimulationResult};

pub use gas::transaction_gas;
pub use route::Route;

/// Gas limit of the simulation call. Deploying the executor takes about
/// 3.5M; the rest is the route.
const SIMULATION_GAS_LIMIT: u64 = 30_000_000;

/// Solidity bindings for the simulator and the executor's errors.
mod abi {
    alloy::sol! {
        /// Mirrors `struct Protocol` in `KairosTypes.sol`; `kind` is the
        /// `AmmKind` discriminant.
        struct Protocol {
            uint8 kind;
            address router;
            bool enabled;
        }

        /// Mirrors `struct SwapStep` in `KairosTypes.sol`.
        struct SwapStep {
            uint16 protocolId;
            uint24 feeP;
            address pool;
            address tokenOut;
            uint256 minAmountOut;
            bytes data;
        }

        /// `KairosSimulator`'s constructor parameters. Never called: the
        /// call's parameter encoding is the constructor-argument encoding.
        function constructorArgs(
            address aavePool,
            uint16[] ids,
            Protocol[] protocols,
            SwapStep[] steps,
            address flashloanToken,
            uint256 flashloanAmount
        );

        /// The shape of the constructor's return data.
        function outcome() returns (bool success, uint256 profit, uint256 gasUsed, bytes revertData);

        /// Mirrors `KairosErrors.sol`.
        #[sol(all_derives)]
        interface KairosErrors {
            error ZeroAddress();
            error NotOperator();
            error Paused();
            error RescueFailed();
            error DeadlineExpired();
            error EmptyRoute();
            error RouteTooLong(uint256 length);
            error RouteNotClosed(address lastTokenOut, address flashloanToken);
            error ZeroProfitFloor();
            error NotAavePool();
            error InvalidInitiator();
            error NotInRoute();
            error ArrayLengthMismatch();
            error RegistryFull();
            error InvalidProtocolId();
            error InvalidAmmKind();
            error UnknownProtocol(uint16 protocolId);
            error ProtocolDisabled(uint16 protocolId);
            error ZeroRouter();
            error DegenerateStep(uint256 stepIndex);
            error ZeroAmountIn(uint256 stepIndex);
            error AmountTooLarge(uint256 stepIndex);
            error InvalidFee(uint256 stepIndex);
            error EmptyReserves(uint256 stepIndex);
            error EncodingRequired(uint256 stepIndex);
            error RawCalldataUnsupported(uint256 stepIndex);
            error SwapFailed(uint256 stepIndex);
            error InsufficientOutput(uint256 stepIndex, uint256 actual, uint256 required);
            error InsufficientProfit(uint256 actual, uint256 required);
            error UnexpectedCallback();
            error NothingOwed();
            error CallbackOverdraw(uint256 owed, uint256 budget);
        }
    }
}

/// `KairosSimulator`'s init code, without constructor arguments.
fn init_code() -> &'static Bytes {
    static CODE: OnceLock<Bytes> = OnceLock::new();
    CODE.get_or_init(|| {
        include_str!("../artifacts/KairosSimulator.bin")
            .trim()
            .parse()
            .expect(
                "artifacts/KairosSimulator.bin is not hex: re-run scripts/export_sim_artifact.sh",
            )
    })
}

/// Runs routes through the executor against live chain state.
#[derive(Debug, Clone)]
pub struct Simulator<P> {
    provider: P,
    lender: Address,
    chain_id: u64,
}

impl<P: Provider> Simulator<P> {
    /// A simulator for the chain described by `profile`, borrowing from its
    /// flash-loan lender.
    pub fn new(provider: P, profile: &ChainProfile) -> Self {
        Self {
            provider,
            lender: profile.flash_loan.lender(),
            chain_id: profile.chain_id,
        }
    }

    /// Simulates `route` on the state at `block`. One `eth_call`.
    ///
    /// A route that reverts is not an error: the result says so, with the
    /// decoded reason. A route that is not profitable reverts with
    /// `InsufficientProfit`, since the simulation's profit floor is 1.
    ///
    /// # Errors
    ///
    /// [`KairosError::NodeConnectionFailed`] if the call fails or its result
    /// does not decode; [`KairosError::SimulationFailed`] if the simulation
    /// itself reverted (for example, the node's gas cap is too low to deploy
    /// the executor).
    pub async fn simulate(&self, route: &Route, block: BlockId) -> Result<SimulationResult> {
        let request = TransactionRequest::default()
            .with_deploy_code(self.call_data(route))
            .with_gas_limit(SIMULATION_GAS_LIMIT);
        let out = self
            .provider
            .call(request)
            .block(block)
            .await
            .map_err(|e| KairosError::SimulationFailed(format!("eth_call at {block}: {e}")))?;
        self.result(route, &out)
    }

    /// Init code plus constructor arguments for simulating `route`.
    fn call_data(&self, route: &Route) -> Bytes {
        let registry = route.registry();
        let args = abi::constructorArgsCall {
            aavePool: self.lender,
            ids: registry.iter().map(|(id, _)| id.0).collect(),
            protocols: registry
                .iter()
                .map(|(_, kind)| abi::Protocol {
                    kind: *kind as u8,
                    router: Address::ZERO,
                    enabled: true,
                })
                .collect(),
            steps: route
                .steps()
                .iter()
                .map(|s| abi::SwapStep {
                    protocolId: s.protocol_id.0,
                    feeP: s.fee_ppm,
                    pool: s.pool,
                    tokenOut: s.token_out,
                    minAmountOut: s.min_amount_out,
                    data: s.data.clone(),
                })
                .collect(),
            flashloanToken: route.flashloan_token(),
            flashloanAmount: route.flashloan_amount(),
        }
        .abi_encode();
        // Drop the selector: what is left is the constructor-argument
        // encoding, appended to the init code.
        [init_code().as_ref(), &args[4..]].concat().into()
    }

    /// Decodes the simulator's return data into a result for `route`.
    fn result(&self, route: &Route, out: &[u8]) -> Result<SimulationResult> {
        let outcome = abi::outcomeCall::abi_decode_returns(out).map_err(|e| {
            KairosError::NodeConnectionFailed(format!("cannot decode simulation result: {e}"))
        })?;
        // The transaction as it would be sent, with every variable field at
        // its widest, as the detector prices it.
        let input = execute_arb_calldata(
            route.steps(),
            route.flashloan_token(),
            route.flashloan_amount(),
            U256::MAX,
            U256::MAX,
        );
        let execution = u64::try_from(outcome.gasUsed).unwrap_or(u64::MAX);
        Ok(SimulationResult {
            success: outcome.success,
            profit: outcome.profit,
            gas_used: transaction_gas(&input, execution, route.registry().len()),
            unsigned_tx_size: worst_case_unsigned_tx_size(self.chain_id, input),
            revert_reason: (!outcome.success).then(|| describe_revert(&outcome.revertData)),
        })
    }
}

/// A readable revert reason: an executor error by name, a Solidity
/// `Error(string)` or `Panic(uint256)`, or the raw data.
pub fn describe_revert(data: &[u8]) -> String {
    if data.is_empty() {
        return "reverted without data".into();
    }
    if let Ok(e) = abi::KairosErrors::KairosErrorsErrors::abi_decode(data) {
        return format!("{e:?}");
    }
    if let Ok(e) = GenericContractError::abi_decode(data) {
        return e.to_string();
    }
    format!("{}", Bytes::copy_from_slice(data))
}

#[cfg(test)]
mod tests;
