//! Arbitrage detection over a [`StateSnapshot`].
//!
//! For each new snapshot, [`Detector::detect`] looks only at cycles through
//! the pools that changed:
//!
//! 1. **Enumerate** every simple cycle of up to `max_hops` through a changed
//!    pool that starts at a configured start token (the tokens Kairos can
//!    borrow).
//! 2. **Screen** each cycle on marginal rates: it can only be profitable if
//!    the product of after-fee spot rates exceeds 1.
//! 3. **Size** survivors with the pools' exact integer quotes, finding the
//!    input that maximizes profit after the flash-loan premium.
//! 4. **Price** the route in wei: profit after the premium is converted to
//!    the wrapped native token and the transaction's fee is subtracted. The fee comes from the
//!    chain's [`GasModel`], given the profile's execution-gas estimate and
//!    the size of the exact `executeArb` transaction the route would send,
//!    so rollup L1 data fees are included.
//!
//! These are estimates; simulation remains the authority on real profit.
//!
//! When nothing is profitable, [`Detector::near_miss`] reports the cycle
//! that came closest and the step it failed at, for shadow-mode logging.
//!
//! No chain constants live here: tokens and gas come from the
//! [`ChainProfile`] and [`DetectorConfig`].

mod cycles;
mod rate;
mod sizing;

use std::time::{SystemTime, UNIX_EPOCH};

use alloy::primitives::aliases::U24;
use alloy::primitives::{Address, I256, U256};
use kairos_core::executor::{execute_arb_calldata, worst_case_unsigned_tx_size};
use kairos_core::{
    ArbHop, ArbOpportunity, ChainProfile, FlashLoanFee, GasEstimates, GasModel, SwapStep,
};
use kairos_dex::{AnyPool, Pool};
use kairos_state::StateSnapshot;
use serde::Deserialize;

use crate::cycles::{Adjacency, Hop, cycles_through};
use crate::rate::{f64_to_u256, spot_rate, u256_to_f64};

/// Detection settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DetectorConfig {
    /// Longest cycle considered, in hops (2 to 4).
    pub max_hops: usize,
    /// Tokens a cycle may start and end at, in priority order. Empty means
    /// the chain's wrapped native token only.
    pub start_tokens: Vec<Address>,
    /// Smallest net profit reported, in wei.
    pub min_profit_wei: U256,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            max_hops: 3,
            start_tokens: Vec::new(),
            min_profit_wei: U256::ZERO,
        }
    }
}

/// Finds profitable cycles in pool snapshots.
#[derive(Debug, Clone)]
pub struct Detector {
    max_hops: usize,
    start_tokens: Vec<Address>,
    min_profit_wei: U256,
    wrapped_native: Address,
    chain_id: u64,
    gas: GasEstimates,
}

impl Detector {
    /// Creates a detector for the chain described by `profile`.
    ///
    /// `max_hops` is clamped to 2..=4.
    pub fn new(config: DetectorConfig, profile: &ChainProfile) -> Self {
        let start_tokens = if config.start_tokens.is_empty() {
            vec![profile.wrapped_native]
        } else {
            config.start_tokens
        };
        Self {
            max_hops: config.max_hops.clamp(2, 4),
            start_tokens,
            min_profit_wei: config.min_profit_wei,
            wrapped_native: profile.wrapped_native,
            chain_id: profile.chain_id,
            gas: profile.gas.clone(),
        }
    }

    /// Profitable cycles through any pool in `changed`, most profitable
    /// first. `fees` prices each route's transaction and `flash_loan` its
    /// borrowing; opportunities whose net profit is below `min_profit_wei`
    /// are dropped.
    pub fn detect(
        &self,
        snapshot: &StateSnapshot,
        changed: &[Address],
        fees: &impl GasModel,
        flash_loan: FlashLoanFee,
    ) -> Vec<ArbOpportunity> {
        let adjacency = Adjacency::new(snapshot);
        let mut found: Vec<ArbOpportunity> = cycles_through(
            &adjacency,
            snapshot,
            changed,
            &self.start_tokens,
            self.max_hops,
        )
        .into_iter()
        .filter(|cycle| spot_log_return(snapshot, cycle).is_some_and(|r| r > 0.0))
        .filter_map(
            |cycle| match self.price(snapshot, &cycle, fees, flash_loan)? {
                Priced::Opportunity(o) => Some(o),
                _ => None,
            },
        )
        .filter(|o| o.net_profit_wei >= self.min_profit_wei)
        .collect();
        found.sort_by(|a, b| b.net_profit_wei.cmp(&a.net_profit_wei));
        found
    }

    /// The cycle through `changed` that came closest to an opportunity
    /// [`Self::detect`] would report, and the step it fell short at. Takes
    /// the same arguments as `detect`.
    ///
    /// A cycle that got further down the pipeline (spot screen, then sizing
    /// against the flash-loan premium, then the transaction fee, then
    /// `min_profit_wei`) is closer than one that stopped earlier. Within a
    /// step, the one with the smallest shortfall in wei wins, or, before
    /// anything is priced in wei, the one with the best spot edge.
    ///
    /// Cycles `detect` would report are skipped, so call this when it found
    /// nothing. `None` if no cycle runs through `changed` or none can be
    /// priced.
    pub fn near_miss(
        &self,
        snapshot: &StateSnapshot,
        changed: &[Address],
        fees: &impl GasModel,
        flash_loan: FlashLoanFee,
    ) -> Option<NearMiss> {
        let adjacency = Adjacency::new(snapshot);
        let cycles = cycles_through(
            &adjacency,
            snapshot,
            changed,
            &self.start_tokens,
            self.max_hops,
        );
        let mut best: Option<NearMiss> = None;
        for cycle in &cycles {
            let Some(log_return) = spot_log_return(snapshot, cycle) else {
                continue;
            };
            let shortfall = if log_return <= 0.0 {
                Shortfall::NoSpotEdge
            } else {
                match self.price(snapshot, cycle, fees, flash_loan) {
                    None => continue,
                    Some(Priced::BelowPremium) => Shortfall::BelowPremium,
                    Some(Priced::BelowGas {
                        profit_wei,
                        fee_wei,
                    }) => Shortfall::BelowGas {
                        profit_wei,
                        fee_wei,
                    },
                    Some(Priced::Opportunity(o)) if o.net_profit_wei < self.min_profit_wei => {
                        Shortfall::BelowMinProfit {
                            net_profit_wei: o.net_profit_wei,
                        }
                    }
                    Some(Priced::Opportunity(_)) => continue,
                }
            };
            let candidate = NearMiss {
                id: cycle_id(snapshot.block(), cycle),
                block_number: snapshot.block(),
                pools: cycle.iter().map(|h| h.pool).collect(),
                spot_edge_bps: log_return.exp_m1() * 10_000.0,
                shortfall,
            };
            if best.as_ref().is_none_or(|b| candidate.is_closer_than(b)) {
                best = Some(candidate);
            }
        }
        best
    }

    /// Sizes and prices `cycle`. `None` if it cannot be priced: a pool or
    /// gas estimate is missing, or the start token has no rate to native.
    fn price(
        &self,
        snapshot: &StateSnapshot,
        cycle: &[Hop],
        fees: &impl GasModel,
        flash_loan: FlashLoanFee,
    ) -> Option<Priced> {
        let Some(amounts) = sizing::optimal(snapshot, cycle, flash_loan) else {
            return Some(Priced::BelowPremium);
        };
        let start = cycle[0].token_in;
        let borrowed = amounts[0];
        let profit = sizing::net_of_loan(amounts[amounts.len() - 1], borrowed, flash_loan);

        let mut hops = Vec::with_capacity(cycle.len());
        let mut total_gas = self.gas.route_overhead();
        for (i, hop) in cycle.iter().enumerate() {
            let pool = snapshot.pool(&hop.pool)?;
            let gas = self.hop_gas(pool, hop, amounts[i])?;
            total_gas += gas;
            hops.push(ArbHop {
                kind: pool.kind(),
                protocol_id: pool.id().protocol_id,
                pool_address: hop.pool,
                token_in: hop.token_in,
                token_out: hop.token_out,
                amount_in: amounts[i],
                expected_out: amounts[i + 1],
                estimated_gas: gas,
            });
        }

        let profit_wei = self.to_native(snapshot, start, profit)?;
        let flash_loan_fee_wei = self.to_native(snapshot, start, flash_loan.premium(borrowed))?;
        let fee = fees.fee(total_gas, self.unsigned_tx_size(&hops, amounts[0]));
        let Some(net_profit_wei) = profit_wei.checked_sub(fee.total()) else {
            return Some(Priced::BelowGas {
                profit_wei,
                fee_wei: fee.total(),
            });
        };
        Some(Priced::Opportunity(ArbOpportunity {
            id: cycle_id(snapshot.block(), cycle),
            hops,
            total_profit_wei: profit_wei,
            flash_loan_fee_wei,
            total_gas,
            fee,
            net_profit_wei,
            block_number: snapshot.block(),
            timestamp_ns: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64),
        }))
    }

    /// Size of the unsigned `executeArb` transaction for `hops`, borrowing
    /// `amount_in` of the first hop's input token, with every variable field
    /// at its widest so the estimate is never short.
    fn unsigned_tx_size(&self, hops: &[ArbHop], amount_in: U256) -> usize {
        // Every family the detector prices is encoded by the executor, so
        // steps carry no calldata of their own.
        let steps: Vec<SwapStep> = hops
            .iter()
            .map(|h| SwapStep {
                protocol_id: h.protocol_id,
                fee_ppm: U24::MAX,
                pool: h.pool_address,
                token_out: h.token_out,
                min_amount_out: U256::MAX,
                data: Default::default(),
            })
            .collect();
        let input = execute_arb_calldata(&steps, hops[0].token_in, amount_in, U256::MAX, U256::MAX);
        worst_case_unsigned_tx_size(self.chain_id, input)
    }

    /// Gas of one hop, including initialized ticks crossed for
    /// concentrated pools. `None` if the profile has no estimate for the
    /// pool's family.
    fn hop_gas(&self, pool: &AnyPool, hop: &Hop, amount_in: U256) -> Option<u64> {
        let base = self.gas.hop(pool.kind())?;
        let ticks = match pool {
            AnyPool::ConcentratedLiquidity(p) => {
                let zero_for_one = hop.token_in == pool.tokens()[0];
                let amount = I256::try_from(amount_in).ok()?;
                p.swap(zero_for_one, amount)?.initialized_ticks_crossed
            }
            _ => 0,
        };
        Some(base + u64::from(ticks) * self.gas.per_initialized_tick)
    }

    /// `amount` of `token` in wei of the native token, at the best spot rate
    /// of any live pool pairing it with the wrapped native token.
    fn to_native(&self, snapshot: &StateSnapshot, token: Address, amount: U256) -> Option<U256> {
        if token == self.wrapped_native {
            return Some(amount);
        }
        let rate = snapshot
            .registry()
            .pools_for_pair(token, self.wrapped_native)
            .filter(|p| !snapshot.is_syncing(&p.address()))
            .filter_map(|p| spot_rate(p, token, self.wrapped_native))
            .fold(None, |best: Option<f64>, r| {
                Some(best.map_or(r, |b| b.max(r)))
            })?;
        f64_to_u256(u256_to_f64(amount) * rate)
    }
}

/// Outcome of sizing and pricing one cycle.
enum Priced {
    /// No input leaves anything after repaying the loan and its premium.
    BelowPremium,
    /// Profitable after the premium, but the transaction fee is larger.
    BelowGas { profit_wei: U256, fee_wei: U256 },
    /// Profitable after the transaction fee; `min_profit_wei` not yet
    /// applied.
    Opportunity(ArbOpportunity),
}

/// The cycle that came closest to an opportunity in one snapshot, from
/// [`Detector::near_miss`].
#[derive(Debug, Clone, PartialEq)]
pub struct NearMiss {
    /// `block:pool>pool>…`, as in [`ArbOpportunity::id`].
    pub id: String,
    pub block_number: u64,
    /// Pools in trading order.
    pub pools: Vec<Address>,
    /// Return of the cycle's after-fee spot rates, in basis points: what an
    /// infinitesimal trade would make before the flash-loan premium, price
    /// impact and gas. Negative if it loses even then.
    pub spot_edge_bps: f64,
    /// The step the cycle fell short at.
    pub shortfall: Shortfall,
}

/// Where a cycle stopped short of being an opportunity, in pipeline order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortfall {
    /// Pool fees cancel any price difference: the cycle loses even on an
    /// infinitesimal trade.
    NoSpotEdge,
    /// A spot edge exists, but at every size price impact and the
    /// flash-loan premium consume it.
    BelowPremium,
    /// Profitable after the premium, but the transaction fee is larger.
    BelowGas { profit_wei: U256, fee_wei: U256 },
    /// Profitable after the transaction fee, but below the configured
    /// `min_profit_wei`.
    BelowMinProfit { net_profit_wei: U256 },
}

impl Shortfall {
    /// Pipeline step reached: later is closer to an opportunity.
    fn step(self) -> u8 {
        match self {
            Self::NoSpotEdge => 0,
            Self::BelowPremium => 1,
            Self::BelowGas { .. } => 2,
            Self::BelowMinProfit { .. } => 3,
        }
    }

    /// Short name for logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::NoSpotEdge => "no_spot_edge",
            Self::BelowPremium => "below_premium",
            Self::BelowGas { .. } => "below_gas",
            Self::BelowMinProfit { .. } => "below_min_profit",
        }
    }
}

impl NearMiss {
    /// Whether `self` came closer to an opportunity than `other`: it reached
    /// a later step, or the same step with a smaller shortfall.
    pub fn is_closer_than(&self, other: &Self) -> bool {
        use std::cmp::Ordering;
        match self.shortfall.step().cmp(&other.shortfall.step()) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => match (self.shortfall, other.shortfall) {
                (
                    Shortfall::BelowGas {
                        profit_wei: p,
                        fee_wei: f,
                    },
                    Shortfall::BelowGas {
                        profit_wei: op,
                        fee_wei: of,
                    },
                ) => f - p < of - op,
                (
                    Shortfall::BelowMinProfit { net_profit_wei: n },
                    Shortfall::BelowMinProfit { net_profit_wei: on },
                ) => n > on,
                _ => self.spot_edge_bps > other.spot_edge_bps,
            },
        }
    }
}

fn cycle_id(block: u64, cycle: &[Hop]) -> String {
    let pools: Vec<String> = cycle.iter().map(|h| h.pool.to_string()).collect();
    format!("{block}:{}", pools.join(">"))
}

/// `Σ ln(rate)` over the cycle's after-fee spot rates; positive means the
/// cycle returns more than it takes for small inputs.
fn spot_log_return(snapshot: &StateSnapshot, cycle: &[Hop]) -> Option<f64> {
    cycle.iter().try_fold(0.0, |acc, hop| {
        let pool = snapshot.pool(&hop.pool)?;
        Some(acc + spot_rate(pool, hop.token_in, hop.token_out)?.ln())
    })
}

#[cfg(test)]
mod tests;
