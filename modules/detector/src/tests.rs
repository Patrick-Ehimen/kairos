use alloy::primitives::{Address, U256};
use kairos_core::{
    ChainProfile, ExecutionFees, FlashLoanConfig, FlashLoanFee, GasEstimates, OpStackFees,
    OperatorFee, PoolTier, ProtocolId,
};
use kairos_dex::math::tick_math::get_sqrt_ratio_at_tick;
use kairos_dex::{AnyPool, ConcentratedLiquidityPool, ConstantProductPool, TickLiquidity};
use kairos_state::StateSnapshot;

use super::*;

// Sorted so USDC < DAI < WETH, matching token0/token1 order.
const USDC: Address = Address::repeat_byte(0x0a);
const DAI: Address = Address::repeat_byte(0x0b);
const WETH: Address = Address::repeat_byte(0x0c);

const E18: u128 = 1_000_000_000_000_000_000;
const E6: u128 = 1_000_000;

fn profile() -> ChainProfile {
    ChainProfile {
        name: "test".into(),
        chain_id: 1,
        multicall3: Address::ZERO,
        wrapped_native: WETH,
        flash_loan: FlashLoanConfig::AaveV3 {
            pool: Address::repeat_byte(0xaa),
        },
        data_fee: None,
        gas: GasEstimates {
            tx_base: 21_000,
            flashloan: 80_000,
            executor_overhead: 30_000,
            per_initialized_tick: 5_000,
            constant_product: Some(60_000),
            concentrated_liquidity: Some(180_000),
            stable_swap: None,
            weighted_pool: None,
            liquidity_book: None,
        },
    }
}

fn detector(config: DetectorConfig) -> Detector {
    Detector::new(config, &profile())
}

/// Constant-product pool with `r0` of the lower token and `r1` of the higher.
fn cp(byte: u8, a: Address, b: Address, r0: u128, r1: u128) -> AnyPool {
    let (t0, t1) = if a < b { (a, b) } else { (b, a) };
    let mut p =
        ConstantProductPool::new(Address::repeat_byte(byte), ProtocolId(1), t0, t1, 3000).unwrap();
    p.set_reserves(U256::from(r0), U256::from(r1));
    p.into()
}

/// USDC/WETH with 1000 WETH at `usdc_per_weth`.
fn usdc_weth(byte: u8, usdc_per_weth: u128) -> AnyPool {
    cp(byte, USDC, WETH, 1000 * usdc_per_weth * E6, 1000 * E18)
}

/// Full-range USDC/WETH concentrated pool near 2000 USDC per WETH (tick
/// 200_311), about 1000 WETH deep, 0.05% fee.
fn usdc_weth_cl(byte: u8) -> AnyPool {
    let mut p = ConcentratedLiquidityPool::new(
        Address::repeat_byte(byte),
        ProtocolId(2),
        USDC,
        WETH,
        500,
        10,
    )
    .unwrap();
    let tick = 200_311;
    let liquidity: u128 = 45_000_000_000_000_000;
    p.set_slot0(get_sqrt_ratio_at_tick(tick).unwrap(), tick, liquidity);
    let net = liquidity as i128;
    p.set_ticks(
        [
            (
                -887_270,
                TickLiquidity {
                    gross: liquidity,
                    net,
                },
            ),
            (
                887_270,
                TickLiquidity {
                    gross: liquidity,
                    net: -net,
                },
            ),
        ],
        kairos_dex::math::tick_math::MIN_TICK..=kairos_dex::math::tick_math::MAX_TICK,
    )
    .unwrap();
    p.into()
}

/// Fees with a zero gas price, so net profit equals gross.
const FREE: ExecutionFees = ExecutionFees { gas_price_wei: 0 };

/// A lender that charges nothing, so tests about pricing and gas are not
/// muddied by the premium. The premium has its own tests below.
const NO_LOAN_FEE: FlashLoanFee = FlashLoanFee::ZERO;

fn snapshot(pools: Vec<AnyPool>) -> StateSnapshot {
    StateSnapshot::from_pools(1, 100, pools.into_iter().map(|p| (p, PoolTier::Hot)))
}

fn all(snap: &StateSnapshot) -> Vec<Address> {
    snap.changed_since(0).collect()
}

fn gross_in_start_token(o: &ArbOpportunity) -> U256 {
    o.hops.last().unwrap().expected_out - o.hops[0].amount_in
}

#[test]
fn finds_two_pool_arb_on_one_pair() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let found = detector(DetectorConfig::default()).detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE);
    assert_eq!(found.len(), 1, "{found:#?}");
    let o = &found[0];

    // Sell WETH where it is dear (pool 2), buy it back where it is cheap.
    assert_eq!(o.hops.len(), 2);
    assert_eq!(o.hops[0].pool_address, Address::repeat_byte(2));
    assert_eq!((o.hops[0].token_in, o.hops[0].token_out), (WETH, USDC));
    assert_eq!(o.hops[1].amount_in, o.hops[0].expected_out);
    assert_eq!(o.total_gas, 131_000 + 2 * 60_000);
    assert_eq!(o.total_profit_wei, gross_in_start_token(o));
    assert_eq!(o.net_profit_wei, o.total_profit_wei);
    assert_eq!(o.block_number, 100);
}

#[test]
fn chosen_size_is_the_profit_maximum() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let o = &detector(DetectorConfig::default()).detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)[0];
    let cycle: Vec<Hop> = o
        .hops
        .iter()
        .map(|h| Hop {
            pool: h.pool_address,
            token_in: h.token_in,
            token_out: h.token_out,
        })
        .collect();
    let x = o.hops[0].amount_in;
    let g = |x: U256| sizing::quote(&snap, &cycle, x).map(|a| a[2].saturating_sub(x));
    let best = g(x).unwrap();
    for delta in [U256::from(1), x / U256::from(1000), x / U256::from(10)] {
        assert!(g(x + delta).unwrap() <= best);
        assert!(g(x - delta).unwrap() <= best);
    }
}

#[test]
fn no_arb_when_spread_is_inside_fees() {
    // 0.3% + 0.3% fees exceed a 0.5% spread.
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2010)]);
    assert!(
        detector(DetectorConfig::default())
            .detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)
            .is_empty()
    );
}

#[test]
fn gas_price_and_min_profit_filter() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let d = detector(DetectorConfig::default());
    let gross = d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)[0].total_profit_wei;

    // Gas that costs more than the gross profit.
    let gas_price_wei = (gross / U256::from(251_000u64) + U256::from(1)).to::<u128>();
    assert!(
        d.detect(
            &snap,
            &all(&snap),
            &ExecutionFees { gas_price_wei },
            NO_LOAN_FEE
        )
        .is_empty()
    );

    let d = detector(DetectorConfig {
        min_profit_wei: gross + U256::from(1),
        ..Default::default()
    });
    assert!(d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE).is_empty());
}

#[test]
fn only_cycles_through_changed_pools() {
    let snap = snapshot(vec![
        usdc_weth(1, 2000),
        usdc_weth(2, 2040),
        usdc_weth(3, 2000),
    ]);
    let d = detector(DetectorConfig::default());
    assert!(d.detect(&snap, &[], &FREE, NO_LOAN_FEE).is_empty());

    // Only pool 1 changed: the 1<>2 cycle, not the equally good 3<>2 one.
    let found = d.detect(&snap, &[Address::repeat_byte(1)], &FREE, NO_LOAN_FEE);
    assert_eq!(found.len(), 1);
    assert!(
        found[0]
            .hops
            .iter()
            .any(|h| h.pool_address == Address::repeat_byte(1))
    );

    // All changed: both cycles through the mispriced pool, best first.
    let found = d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE);
    assert_eq!(found.len(), 2);
    assert!(found[0].net_profit_wei >= found[1].net_profit_wei);
}

#[test]
fn concentrated_and_constant_product_arb_counts_tick_gas() {
    // The concentrated pool sits near 2000; the constant-product pool at 2060.
    let snap = snapshot(vec![usdc_weth_cl(1), usdc_weth(2, 2060)]);
    let found = detector(DetectorConfig::default()).detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE);
    assert_eq!(found.len(), 1, "{found:#?}");
    let o = &found[0];
    let cl_hop = o
        .hops
        .iter()
        .find(|h| h.pool_address == Address::repeat_byte(1))
        .unwrap();
    assert!(cl_hop.estimated_gas >= 180_000);
    assert!(o.net_profit_wei > U256::ZERO);
}

#[test]
fn non_native_start_token_is_valued_in_wei() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let found = detector(DetectorConfig {
        start_tokens: vec![USDC],
        ..Default::default()
    })
    .detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE);
    assert_eq!(found.len(), 1);
    let o = &found[0];
    assert_eq!(o.hops[0].token_in, USDC);
    // Profit in USDC (6 decimals) converted at ~2000-2040 USDC per WETH.
    let usdc = gross_in_start_token(o);
    let wei = o.total_profit_wei;
    let implied = u256_to_f64(usdc) * 1e12 / u256_to_f64(wei);
    assert!((1990.0..2050.0).contains(&implied), "{implied}");
}

#[test]
fn triangle_needs_three_hops() {
    // WETH -> USDC at 2000, USDC -> DAI 1:1, DAI -> WETH at 1900: buying
    // WETH with DAI is cheap, so WETH -> USDC -> DAI -> WETH pays.
    let pools = vec![
        usdc_weth(1, 2000),
        cp(2, USDC, DAI, 10_000_000 * E6, 10_000_000 * E18),
        cp(3, DAI, WETH, 1900 * 1000 * E18, 1000 * E18),
    ];
    let snap = snapshot(pools);
    let two = detector(DetectorConfig {
        max_hops: 2,
        ..Default::default()
    });
    assert!(
        two.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)
            .is_empty()
    );

    let found = detector(DetectorConfig::default()).detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE);
    assert_eq!(found.len(), 1, "{found:#?}");
    let path: Vec<_> = found[0].hops.iter().map(|h| h.token_in).collect();
    assert_eq!(path, vec![WETH, USDC, DAI]);
}

/// Base-like OP Stack fees: a 0.006 gwei gas price and the L1 parameters
/// read from Base on 2026-11-26.
fn op_stack(gas_price_wei: u128) -> OpStackFees {
    OpStackFees {
        gas_price_wei,
        l1_base_fee: U256::from(59_208_556u64),
        blob_base_fee: U256::from(3_067_131u64),
        base_fee_scalar: 2269,
        blob_base_fee_scalar: 1_055_762,
        operator_fee: OperatorFee::Jovian {
            scalar: 0,
            constant: 0,
        },
    }
}

#[test]
fn op_stack_l1_data_fee_is_charged() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let d = detector(DetectorConfig::default());
    let fees = op_stack(6_000_000);
    let o = &d.detect(&snap, &all(&snap), &fees, NO_LOAN_FEE)[0];
    assert_eq!(
        o.fee.execution_wei,
        U256::from(o.total_gas) * U256::from(6_000_000u64)
    );
    // A two-hop executeArb is 708 bytes of calldata, about 790 unsigned.
    let l1 = o.fee.l1_data_wei;
    assert!(
        l1 > fees.l1_data_fee_upper_bound(780) && l1 < fees.l1_data_fee_upper_bound(820),
        "{l1}"
    );
    assert_eq!(o.fee.operator_wei, U256::ZERO);
    assert_eq!(o.net_profit_wei, o.total_profit_wei - o.fee.total());
}

#[test]
fn longer_routes_pay_more_l1_data_fee() {
    let pools = vec![
        usdc_weth(1, 2000),
        cp(2, USDC, DAI, 10_000_000 * E6, 10_000_000 * E18),
        cp(3, DAI, WETH, 1900 * 1000 * E18, 1000 * E18),
        usdc_weth(4, 2040),
    ];
    let snap = snapshot(pools);
    let found =
        detector(DetectorConfig::default()).detect(&snap, &all(&snap), &op_stack(0), NO_LOAN_FEE);
    let l1 = |hops: usize| {
        found
            .iter()
            .find(|o| o.hops.len() == hops)
            .map(|o| o.fee.l1_data_wei)
            .unwrap()
    };
    assert!(l1(3) > l1(2));
}

fn loan_fee(bps: u64) -> FlashLoanFee {
    FlashLoanFee::from_bps(bps).unwrap()
}

fn cycle_of(o: &ArbOpportunity) -> Vec<Hop> {
    o.hops
        .iter()
        .map(|h| Hop {
            pool: h.pool_address,
            token_in: h.token_in,
            token_out: h.token_out,
        })
        .collect()
}

#[test]
fn flash_loan_premium_is_subtracted_from_profit() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let d = detector(DetectorConfig::default());
    let fee = loan_fee(5);
    let o = &d.detect(&snap, &all(&snap), &FREE, fee)[0];

    let borrowed = o.hops[0].amount_in;
    let premium = fee.premium(borrowed);
    assert!(premium > U256::ZERO);
    assert_eq!(o.flash_loan_fee_wei, premium);
    assert_eq!(o.total_profit_wei, gross_in_start_token(o) - premium);
    assert_eq!(o.net_profit_wei, o.total_profit_wei);

    let free = &d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)[0];
    assert_eq!(free.flash_loan_fee_wei, U256::ZERO);
    assert!(o.total_profit_wei < free.total_profit_wei);
}

#[test]
fn premium_above_the_edge_kills_the_arb() {
    // Marginal edge: 2020/2000 × 0.997² ≈ 1.0039, about 39 bps.
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2020)]);
    let d = detector(DetectorConfig::default());
    assert_eq!(d.detect(&snap, &all(&snap), &FREE, loan_fee(30)).len(), 1);
    assert!(d.detect(&snap, &all(&snap), &FREE, loan_fee(40)).is_empty());
}

#[test]
fn premium_shrinks_the_optimal_size_to_the_net_maximum() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let d = detector(DetectorConfig::default());
    let fee = loan_fee(50);
    let o = &d.detect(&snap, &all(&snap), &FREE, fee)[0];
    let free = &d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)[0];
    // A premium is a marginal cost, so the best loan is smaller.
    assert!(o.hops[0].amount_in < free.hops[0].amount_in);

    // And the chosen size maximizes profit after the premium.
    let cycle = cycle_of(o);
    let net = |x: U256| sizing::quote(&snap, &cycle, x).map(|a| sizing::net_of_loan(a[2], x, fee));
    let x = o.hops[0].amount_in;
    let best = net(x).unwrap();
    for delta in [U256::from(1), x / U256::from(1000), x / U256::from(10)] {
        assert!(net(x + delta).unwrap() <= best);
        assert!(net(x - delta).unwrap() <= best);
    }
}

// ---- near misses ----

#[test]
fn near_miss_without_a_spot_edge() {
    // 0.3% + 0.3% fees exceed a 0.5% spread: 2010/2000 × 0.997² ≈ 0.99898.
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2010)]);
    let m = detector(DetectorConfig::default())
        .near_miss(&snap, &all(&snap), &FREE, NO_LOAN_FEE)
        .unwrap();
    assert_eq!(m.shortfall, Shortfall::NoSpotEdge);
    // The better direction sells WETH where it is dear: about -10 bps.
    assert_eq!(m.pools, [Address::repeat_byte(2), Address::repeat_byte(1)]);
    assert!((m.spot_edge_bps + 10.2).abs() < 0.1, "{}", m.spot_edge_bps);
    assert_eq!(m.block_number, 100);
}

#[test]
fn near_miss_below_the_premium() {
    // About 39 bps of edge against a 40 bps premium.
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2020)]);
    let m = detector(DetectorConfig::default())
        .near_miss(&snap, &all(&snap), &FREE, loan_fee(40))
        .unwrap();
    assert_eq!(m.shortfall, Shortfall::BelowPremium);
    assert!((m.spot_edge_bps - 39.0).abs() < 1.0, "{}", m.spot_edge_bps);
}

#[test]
fn near_miss_below_gas_reports_profit_and_fee() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let d = detector(DetectorConfig::default());
    let profit = d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)[0].total_profit_wei;
    let gas_price_wei = (profit / U256::from(251_000u64) + U256::from(1)).to::<u128>();
    let fees = ExecutionFees { gas_price_wei };
    assert!(d.detect(&snap, &all(&snap), &fees, NO_LOAN_FEE).is_empty());

    let m = d.near_miss(&snap, &all(&snap), &fees, NO_LOAN_FEE).unwrap();
    let Shortfall::BelowGas {
        profit_wei,
        fee_wei,
    } = m.shortfall
    else {
        panic!("{m:?}");
    };
    assert_eq!(profit_wei, profit);
    assert_eq!(fee_wei, U256::from(251_000u64) * U256::from(gas_price_wei));
    assert!(fee_wei > profit_wei);
}

#[test]
fn near_miss_below_min_profit() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let net = detector(DetectorConfig::default()).detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE)[0]
        .net_profit_wei;
    let d = detector(DetectorConfig {
        min_profit_wei: net + U256::from(1),
        ..Default::default()
    });
    let m = d.near_miss(&snap, &all(&snap), &FREE, NO_LOAN_FEE).unwrap();
    assert_eq!(
        m.shortfall,
        Shortfall::BelowMinProfit {
            net_profit_wei: net
        }
    );
}

#[test]
fn near_miss_skips_what_detect_reports() {
    // One direction is an opportunity; the near miss is the other one.
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2040)]);
    let d = detector(DetectorConfig::default());
    let found = d.detect(&snap, &all(&snap), &FREE, NO_LOAN_FEE);
    let m = d.near_miss(&snap, &all(&snap), &FREE, NO_LOAN_FEE).unwrap();
    assert_ne!(m.id, found[0].id);
    assert_eq!(m.shortfall, Shortfall::NoSpotEdge);
}

#[test]
fn near_miss_prefers_the_step_reached_then_the_smallest_gap() {
    let miss = |shortfall, spot_edge_bps| NearMiss {
        id: String::new(),
        block_number: 0,
        pools: Vec::new(),
        spot_edge_bps,
        shortfall,
    };
    let gas = |profit: u64, fee: u64| Shortfall::BelowGas {
        profit_wei: U256::from(profit),
        fee_wei: U256::from(fee),
    };
    // A later step wins whatever the spot edge.
    assert!(miss(Shortfall::BelowPremium, 1.0).is_closer_than(&miss(Shortfall::NoSpotEdge, 9.0)));
    assert!(miss(gas(1, 100), 1.0).is_closer_than(&miss(Shortfall::BelowPremium, 9.0)));
    // Within a step: the larger spot edge, or the smaller shortfall in wei.
    assert!(miss(Shortfall::NoSpotEdge, -1.0).is_closer_than(&miss(Shortfall::NoSpotEdge, -5.0)));
    assert!(miss(gas(90, 100), 1.0).is_closer_than(&miss(gas(10, 30), 9.0)));
}

#[test]
fn near_miss_needs_a_cycle_through_changed() {
    let snap = snapshot(vec![usdc_weth(1, 2000), usdc_weth(2, 2010)]);
    let d = detector(DetectorConfig::default());
    assert!(d.near_miss(&snap, &[], &FREE, NO_LOAN_FEE).is_none());
}
