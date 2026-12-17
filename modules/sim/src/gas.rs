//! From the simulator's measured execution gas to a transaction's gas.

/// Every transaction's base cost.
const TX_BASE: u64 = 21_000;
/// Calldata gas per token (EIP-2028): a zero byte is one token, a non-zero
/// byte four.
const STANDARD_TOKEN_COST: u64 = 4;
/// EIP-7623 floor per token, charged instead when it is higher.
const FLOOR_TOKEN_COST: u64 = 10;
/// Surcharge of a cold `SLOAD` over a warm one (EIP-2929: 2100 − 100).
const COLD_SLOAD_SURCHARGE: u64 = 2_000;
/// Executor slots every route reads besides its protocols: the caller's
/// `isOperator` entry and `paused`.
const FIXED_COLD_SLOTS: u64 = 2;

/// Gas of an `executeArb` transaction with calldata `input`, given the
/// execution gas the simulator measured for a route using `protocols`
/// distinct protocol ids.
///
/// The simulator's executor was deployed in the same call, so the slots its
/// constructor wrote are warm when the route reads them; in a real
/// transaction they are cold. Those are the caller's `isOperator` entry,
/// `paused`, and one registry slot per protocol id, each charged here.
///
/// Calldata is priced with the Prague rules (EIP-7623) that OP Stack chains
/// have had since Isthmus: the larger of the standard cost plus execution
/// and the calldata floor. For an arbitrage, execution gas dominates and the
/// floor never binds.
pub fn transaction_gas(input: &[u8], execution: u64, protocols: usize) -> u64 {
    let zeros = input.iter().filter(|&&b| b == 0).count() as u64;
    let tokens = zeros + 4 * (input.len() as u64 - zeros);
    let cold = (FIXED_COLD_SLOTS + protocols as u64) * COLD_SLOAD_SURCHARGE;
    let standard = STANDARD_TOKEN_COST * tokens + execution.saturating_add(cold);
    TX_BASE + standard.max(FLOOR_TOKEN_COST * tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_cost_with_cold_surcharge() {
        // 2 zero bytes (2 tokens) and 3 non-zero (12 tokens): 14 tokens.
        let input = [0, 1, 0, 2, 3];
        assert_eq!(
            transaction_gas(&input, 100_000, 2),
            21_000 + 4 * 14 + 100_000 + 4 * 2_000
        );
    }

    #[test]
    fn calldata_floor_binds_for_cheap_execution() {
        let input = [0xff; 1_000]; // 4000 tokens
        assert_eq!(transaction_gas(&input, 0, 0), 21_000 + 10 * 4_000);
    }
}
