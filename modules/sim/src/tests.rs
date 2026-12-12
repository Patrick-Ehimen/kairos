use alloy::primitives::{Address, Bytes, U256, aliases::U24};
use alloy::providers::{Provider, ProviderBuilder, mock::Asserter};
use alloy::sol_types::{SolCall, SolError};
use kairos_core::{
    AmmKind, ChainProfile, FlashLoanConfig, GasEstimates, KairosError, PoolTier, ProtocolId,
};
use kairos_dex::math::tick_math::get_sqrt_ratio_at_tick;
use kairos_dex::{AnyPool, ConcentratedLiquidityPool, ConstantProductPool};
use kairos_state::StateSnapshot;

use super::*;

const USDC: Address = Address::repeat_byte(0x0a);
const WETH: Address = Address::repeat_byte(0x0c);
const LENDER: Address = Address::repeat_byte(0xaa);
const V2: Address = Address::repeat_byte(1);
const V3: Address = Address::repeat_byte(2);
const V2_B: Address = Address::repeat_byte(3);

fn profile() -> ChainProfile {
    ChainProfile {
        name: "test".into(),
        chain_id: 8453,
        multicall3: Address::ZERO,
        wrapped_native: WETH,
        flash_loan: FlashLoanConfig::AaveV3 { pool: LENDER },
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

fn cp(address: Address, id: u16) -> AnyPool {
    let mut p = ConstantProductPool::new(address, ProtocolId(id), USDC, WETH, 3000).unwrap();
    p.set_reserves(
        U256::from(2_000_000u64) * U256::from(10u64.pow(6)),
        U256::from(10u128.pow(21)),
    );
    p.into()
}

fn cl(address: Address, id: u16) -> AnyPool {
    let mut p =
        ConcentratedLiquidityPool::new(address, ProtocolId(id), USDC, WETH, 500, 10).unwrap();
    let tick = 200_311;
    p.set_slot0(get_sqrt_ratio_at_tick(tick).unwrap(), tick, 1);
    p.into()
}

fn snapshot() -> StateSnapshot {
    StateSnapshot::from_pools(
        1,
        100,
        [cp(V2, 1), cl(V3, 2), cp(V2_B, 1)].map(|p| (p, PoolTier::Hot)),
    )
}

const AMOUNT: U256 = U256::from_limbs([10u64.pow(18), 0, 0, 0]);

fn v2_then_v3() -> Route {
    Route::new(&snapshot(), &[(V2, WETH, USDC), (V3, USDC, WETH)], AMOUNT).unwrap()
}

fn simulator(asserter: Asserter) -> Simulator<impl Provider> {
    Simulator::new(
        ProviderBuilder::new().connect_mocked_client(asserter),
        &profile(),
    )
}

#[test]
fn route_builds_steps_and_registry() {
    let r = Route::new(&snapshot(), &[(V3, WETH, USDC), (V2, USDC, WETH)], AMOUNT).unwrap();
    assert_eq!(r.flashloan_token(), WETH);
    assert_eq!(r.flashloan_amount(), AMOUNT);
    assert_eq!(r.steps().len(), 2);
    assert_eq!((r.steps()[0].pool, r.steps()[0].token_out), (V3, USDC));
    assert_eq!(r.steps()[0].fee_ppm, U24::ZERO);
    assert_eq!(r.steps()[1].fee_ppm, U24::from(3000));
    assert!(r.steps().iter().all(|s| s.min_amount_out.is_zero()));
    // Ascending by id, whatever the hop order.
    assert_eq!(
        r.registry(),
        &[
            (ProtocolId(1), AmmKind::ConstantProduct),
            (ProtocolId(2), AmmKind::ConcentratedLiquidity)
        ]
    );
}

#[test]
fn registry_lists_each_protocol_once() {
    let r = Route::new(&snapshot(), &[(V2, WETH, USDC), (V2_B, USDC, WETH)], AMOUNT).unwrap();
    assert_eq!(r.registry(), &[(ProtocolId(1), AmmKind::ConstantProduct)]);
}

#[test]
fn route_rejects_bad_hops() {
    let snap = snapshot();
    let bad = |hops: &[(Address, Address, Address)]| Route::new(&snap, hops, AMOUNT).unwrap_err();

    assert!(matches!(bad(&[]), KairosError::ConfigError(_)));
    // Does not return to WETH.
    assert!(matches!(
        bad(&[(V2, WETH, USDC)]),
        KairosError::ConfigError(_)
    ));
    // Second hop sells a token the route does not hold.
    assert!(matches!(
        bad(&[(V2, WETH, USDC), (V3, WETH, USDC)]),
        KairosError::ConfigError(_)
    ));
    assert!(matches!(
        bad(&[(Address::repeat_byte(9), WETH, USDC), (V3, USDC, WETH)]),
        KairosError::PoolNotFound(_)
    ));
    assert!(matches!(
        bad(&[(V2, WETH, Address::repeat_byte(0xee)), (V3, USDC, WETH)]),
        KairosError::InvalidTokenPair { .. }
    ));
}

#[test]
fn route_rejects_one_id_for_two_families() {
    let snap =
        StateSnapshot::from_pools(1, 100, [cp(V2, 1), cl(V3, 1)].map(|p| (p, PoolTier::Hot)));
    let err = Route::new(&snap, &[(V2, WETH, USDC), (V3, USDC, WETH)], AMOUNT).unwrap_err();
    assert!(matches!(err, KairosError::ConfigError(_)), "{err}");
}

#[test]
fn init_code_is_embedded() {
    let code = init_code();
    // Solidity init code starts by setting up the free-memory pointer.
    assert!(code.starts_with(&[0x60, 0x80, 0x60, 0x40]), "{code}");
    assert!(code.len() > 10_000);
}

#[test]
fn call_data_is_init_code_then_constructor_arguments() {
    let sim = simulator(Asserter::new());
    let route = v2_then_v3();
    let data = sim.call_data(&route);
    let code = init_code();
    assert!(data.starts_with(code));

    let args = abi::constructorArgsCall::abi_decode_raw(&data[code.len()..]).unwrap();
    assert_eq!(args.aavePool, LENDER);
    assert_eq!(args.ids, vec![1, 2]);
    assert_eq!(
        args.protocols.iter().map(|p| p.kind).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(
        args.protocols
            .iter()
            .all(|p| p.enabled && p.router.is_zero())
    );
    assert_eq!(args.steps.len(), 2);
    assert_eq!(args.steps[0].pool, V2);
    assert_eq!(args.steps[0].feeP, U24::from(3000));
    assert_eq!(args.steps[1].tokenOut, WETH);
    assert_eq!(args.flashloanToken, WETH);
    assert_eq!(args.flashloanAmount, AMOUNT);
}

fn outcome(success: bool, profit: u64, gas: u64, revert: Bytes) -> Bytes {
    abi::outcomeCall::abi_encode_returns(&abi::outcomeReturn {
        success,
        profit: U256::from(profit),
        gasUsed: U256::from(gas),
        revertData: revert,
    })
    .into()
}

#[tokio::test]
async fn simulate_reports_a_profitable_route() {
    let asserter = Asserter::new();
    asserter.push_success(&outcome(true, 12_345, 250_000, Bytes::new()));
    let route = v2_then_v3();

    let r = simulator(asserter.clone())
        .simulate(&route, BlockId::number(100))
        .await
        .unwrap();

    assert!(r.success);
    assert_eq!(r.profit, U256::from(12_345));
    assert_eq!(r.revert_reason, None);
    let input = execute_arb_calldata(route.steps(), WETH, AMOUNT, U256::MAX, U256::MAX);
    assert_eq!(r.gas_used, transaction_gas(&input, 250_000, 2));
    assert!(r.gas_used > 250_000 + 21_000);
    assert_eq!(r.unsigned_tx_size, worst_case_unsigned_tx_size(8453, input));
    assert!(asserter.read_q().is_empty(), "exactly one call");
}

#[tokio::test]
async fn simulate_reports_a_revert_by_name() {
    let asserter = Asserter::new();
    let reason = abi::KairosErrors::InsufficientProfit {
        actual: U256::ZERO,
        required: U256::from(1),
    }
    .abi_encode();
    asserter.push_success(&outcome(false, 0, 180_000, reason.into()));

    let r = simulator(asserter)
        .simulate(&v2_then_v3(), BlockId::latest())
        .await
        .unwrap();

    assert!(!r.success);
    assert_eq!(r.profit, U256::ZERO);
    let reason = r.revert_reason.unwrap();
    assert!(reason.contains("InsufficientProfit"), "{reason}");
}

#[tokio::test]
async fn simulate_surfaces_node_errors() {
    let asserter = Asserter::new();
    asserter.push_failure_msg("execution reverted");
    let err = simulator(asserter)
        .simulate(&v2_then_v3(), BlockId::latest())
        .await
        .unwrap_err();
    assert!(matches!(err, KairosError::SimulationFailed(_)), "{err}");
}

#[test]
fn describes_reverts() {
    assert_eq!(describe_revert(&[]), "reverted without data");

    let kairos = abi::KairosErrors::UnknownProtocol { protocolId: 7 }.abi_encode();
    let d = describe_revert(&kairos);
    assert!(d.contains("UnknownProtocol") && d.contains('7'), "{d}");

    let k = alloy::sol_types::Revert::from("UniswapV2: K").abi_encode();
    assert!(describe_revert(&k).contains("UniswapV2: K"));

    assert_eq!(describe_revert(&[0xde, 0xad]), "0xdead");
}
