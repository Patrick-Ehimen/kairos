//! What borrowing a route's input costs.
//!
//! Every Kairos route is funded by a flash loan, and the lender charges a
//! premium on the amount borrowed. The premium is paid in the borrowed token
//! and grows with the loan, so it changes which input size is most
//! profitable: the detector sizes routes on profit after the premium, not
//! before it.
//!
//! [`FlashLoanConfig`] says where the loan comes from (the chain profile's
//! `[flash_loan]` table). [`FlashLoanFee`] is the lender's live fee, read from
//! the chain, since governance can change it.

use alloy::primitives::{Address, U256};
use serde::Deserialize;

/// Where routes borrow from, as set in the chain profile's `[flash_loan]`
/// table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FlashLoanConfig {
    /// Aave V3 `flashLoanSimple`. The premium is the pool's
    /// `FLASHLOAN_PREMIUM_TOTAL()`.
    AaveV3 {
        /// The market's `Pool` (proxy) contract.
        pool: Address,
    },
}

impl FlashLoanConfig {
    /// The contract the executor borrows from.
    pub fn lender(&self) -> Address {
        match self {
            Self::AaveV3 { pool } => *pool,
        }
    }
}

/// Basis points in one whole: Aave's `PERCENTAGE_FACTOR`.
const BPS: u64 = 10_000;

/// A flash-loan lender's fee, as read from the chain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlashLoanFee {
    /// Premium in basis points of the amount borrowed (`5` is 0.05%).
    premium_bps: u64,
}

impl FlashLoanFee {
    /// A lender that charges nothing.
    pub const ZERO: Self = Self { premium_bps: 0 };

    /// A premium of `premium_bps` basis points, or `None` above 100%.
    pub fn from_bps(premium_bps: u64) -> Option<Self> {
        (premium_bps <= BPS).then_some(Self { premium_bps })
    }

    /// Premium in basis points of the amount borrowed.
    pub fn premium_bps(&self) -> u64 {
        self.premium_bps
    }

    /// Premium owed on a loan of `amount`, in the borrowed token's raw units.
    ///
    /// Rounds up, as the Aave V3 pool charges it (`percentMulCeil`):
    /// `ceil(amount × bps / 10000)`. A fork test caught the difference from
    /// half-up rounding: a loan whose exact premium ended in .2005 was
    /// charged the next wei. Computed without overflow for any `amount`.
    pub fn premium(&self, amount: U256) -> U256 {
        let bps = U256::from(self.premium_bps);
        let whole = U256::from(BPS);
        // amount = q·10000 + r, so ceil(amount·bps/10000)
        // = q·bps + ceil(r·bps/10000) exactly.
        let (q, r) = amount.div_rem(whole);
        q * bps + (r * bps).div_ceil(whole)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Aave's formula, computed directly for inputs small enough not to
    /// overflow.
    fn percent_mul_ceil(amount: u128, bps: u128) -> u128 {
        (amount * bps).div_ceil(10_000)
    }

    #[test]
    fn premium_matches_aave_percent_mul_ceil() {
        let fee = FlashLoanFee::from_bps(5).unwrap();
        for amount in [
            0u128,
            1,
            999,
            1_000,
            1_999,
            2_000,
            10_000,
            12_001,
            123_456_789,
            10u128.pow(24),
        ] {
            assert_eq!(
                fee.premium(U256::from(amount)),
                U256::from(percent_mul_ceil(amount, 5)),
                "amount {amount}"
            );
        }
    }

    #[test]
    fn premium_does_not_overflow() {
        let fee = FlashLoanFee::from_bps(BPS).unwrap();
        assert_eq!(fee.premium(U256::MAX), U256::MAX);
    }

    #[test]
    fn zero_fee_and_bounds() {
        assert_eq!(
            FlashLoanFee::ZERO.premium(U256::from(10u64.pow(18))),
            U256::ZERO
        );
        assert!(FlashLoanFee::from_bps(BPS + 1).is_none());
    }

    #[test]
    fn config_parses() {
        let c: FlashLoanConfig = toml::from_str(
            "kind = \"aave_v3\"\npool = \"0xA238Dd80C259a72e81d7e4664a9801593F98d1c5\"",
        )
        .unwrap();
        assert_eq!(
            c.lender(),
            "0xA238Dd80C259a72e81d7e4664a9801593F98d1c5"
                .parse::<Address>()
                .unwrap()
        );
    }

    /// The loan from the Base fork test that exposed half-up rounding: its
    /// exact premium is …221.2005 wei, and Aave charged …222.
    #[test]
    fn premium_matches_a_loan_charged_on_base() {
        let fee = FlashLoanFee::from_bps(5).unwrap();
        let amount: U256 = "1449168433542442401".parse().unwrap();
        let charged: U256 = "724584216771222".parse().unwrap();
        assert_eq!(fee.premium(amount), charged);
    }
}
