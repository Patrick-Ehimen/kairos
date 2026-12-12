//! A route in the form the executor runs it.

use std::collections::BTreeMap;

use alloy::primitives::{Address, U256};
use kairos_core::{AmmKind, ArbOpportunity, KairosError, ProtocolId, Result, SwapStep};
use kairos_dex::Pool;
use kairos_state::StateSnapshot;

/// A closed cycle of executor steps, funded by a flash loan.
///
/// Steps carry no slippage floor (`min_amount_out` is zero), so a simulation
/// reports what the route really yields instead of reverting on a floor set
/// from stale state. The route's profit floor is applied by the simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    steps: Vec<SwapStep>,
    registry: Vec<(ProtocolId, AmmKind)>,
    flashloan_token: Address,
    flashloan_amount: U256,
}

impl Route {
    /// Borrows `amount` of the first hop's input and swaps through `hops`,
    /// each `(pool, token_in, token_out)`, using the pools in `snapshot`.
    ///
    /// # Errors
    ///
    /// - [`KairosError::PoolNotFound`] if a pool is not in the snapshot;
    /// - [`KairosError::InvalidTokenPair`] if a pool does not hold a hop's
    ///   tokens;
    /// - [`KairosError::InvalidSwapStep`] if a step would revert on chain;
    /// - [`KairosError::ConfigError`] if the route is empty, its hops do not
    ///   chain, it does not end in the token it borrows, or one protocol id
    ///   is used with two math families.
    pub fn new(
        snapshot: &StateSnapshot,
        hops: &[(Address, Address, Address)],
        amount: U256,
    ) -> Result<Self> {
        let invalid = |reason: String| Err(KairosError::ConfigError(reason));
        let Some(&(_, start, _)) = hops.first() else {
            return invalid("empty route".into());
        };
        let mut steps = Vec::with_capacity(hops.len());
        let mut registry = BTreeMap::new();
        let mut token = start;
        for &(address, token_in, token_out) in hops {
            if token_in != token {
                return invalid(format!(
                    "hop through {address} sells {token_in}, but the route holds {token}"
                ));
            }
            let pool = snapshot
                .pool(&address)
                .ok_or(KairosError::PoolNotFound(address))?;
            let step = pool.swap_step(token_in, token_out, U256::ZERO)?;
            if let Some(kind) = registry.insert(step.protocol_id, pool.kind())
                && kind != pool.kind()
            {
                return invalid(format!(
                    "protocol id {} is both {kind:?} and {:?}",
                    step.protocol_id.0,
                    pool.kind()
                ));
            }
            steps.push(step);
            token = token_out;
        }
        if token != start {
            return invalid(format!("route borrows {start} but ends in {token}"));
        }
        Ok(Self {
            steps,
            registry: registry.into_iter().collect(),
            flashloan_token: start,
            flashloan_amount: amount,
        })
    }

    /// The route the detector found, at the size it chose.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    pub fn from_opportunity(
        snapshot: &StateSnapshot,
        opportunity: &ArbOpportunity,
    ) -> Result<Self> {
        let hops: Vec<_> = opportunity
            .hops
            .iter()
            .map(|h| (h.pool_address, h.token_in, h.token_out))
            .collect();
        let amount = opportunity.hops.first().map_or(U256::ZERO, |h| h.amount_in);
        Self::new(snapshot, &hops, amount)
    }

    /// Executor steps, in order.
    pub fn steps(&self) -> &[SwapStep] {
        &self.steps
    }

    /// The protocol ids the route uses and their math families, ascending
    /// by id: the executor registry it needs.
    pub fn registry(&self) -> &[(ProtocolId, AmmKind)] {
        &self.registry
    }

    /// Token borrowed, which the route starts and ends in.
    pub fn flashloan_token(&self) -> Address {
        self.flashloan_token
    }

    /// Raw amount borrowed.
    pub fn flashloan_amount(&self) -> U256 {
        self.flashloan_amount
    }
}
