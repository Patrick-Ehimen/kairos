//! Detector, simulator and executor checked against each other on a local
//! fork of Base.
//!
//! Needs `anvil` and `forge` on `PATH` and an archive RPC URL in
//! `KAIROS_FORK_URL`. Ignored by default:
//!
//! ```sh
//! KAIROS_FORK_URL=https://… cargo test -p kairos-e2e --test fork -- --ignored --nocapture
//! ```
//!
//! The fork is pinned to [`FORK_BLOCK`], so runs are repeatable, and anvil
//! caches what it fetches: the first run costs a few thousand RPC calls,
//! later ones almost none.
//!
//! For each scenario a trader knocks the Aerodrome volatile WETH/USDC pool
//! off the market price, then every opportunity the detector finds is
//! simulated and executed for real through a deployed `KairosExecutorL2`,
//! each from the same fork snapshot. The test checks that:
//!
//! - the detector's profit estimate matches the simulation;
//! - the simulation's profit matches the real transaction's exactly;
//! - the lender's premium matches the one the detector charged;
//! - the simulation's gas matches the real receipt's.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use alloy::eips::BlockId;
use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::node_bindings::{Anvil, AnvilInstance};
use alloy::primitives::{Address, Bytes, U256, address};
use alloy::providers::ext::AnvilApi;
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::{TransactionReceipt, TransactionRequest};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol_types::SolCall;
use kairos_core::executor::execute_arb_calldata;
use kairos_core::{ArbOpportunity, ChainFees, ChainProfile, FlashLoanFee};
use kairos_detector::{Detector, DetectorConfig};
use kairos_sim::{Route, Simulator};
use kairos_state::{FeeReader, PoolLoader, StateConfig, StateSnapshot};

/// Base block the fork starts from.
const FORK_BLOCK: u64 = 69_392_760;

const WETH: Address = address!("0x4200000000000000000000000000000000000006");
const USDC: Address = address!("0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
/// Aerodrome volatile WETH/USDC, the pool each scenario moves.
const AERODROME: Address = address!("0xcDAC0d6c6C59727a65F871236188350531885C43");
/// The pools the test trades: Uniswap V3 0.05%, Aerodrome volatile and
/// Slipstream WETH/USDC.
const FORK_POOLS: [Address; 3] = [
    address!("0xd0b53D9277642d899DF5C87A3966A349A798F224"),
    AERODROME,
    address!("0xb2cc224c1c9feE385f8ad6a55b4d94E92359DC59"),
];

/// Share of the Aerodrome pool's reserve of the token sold that the trader
/// dumps into it, in basis points. 1% moves its price about 2%, well past
/// the 0.3% + 0.05% + 0.05% a two-pool arb pays in fees.
const DUMP_BPS: u64 = 100;

mod abi {
    alloy::sol! {
        #[sol(rpc)]
        interface IERC20 {
            function balanceOf(address) external view returns (uint256);
            function transfer(address, uint256) external returns (bool);
        }

        #[sol(rpc)]
        interface IAerodromePool {
            function getReserves() external view returns (uint256, uint256, uint256);
            function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256);
            function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes data) external;
        }

        struct Protocol {
            uint8 kind;
            address router;
            bool enabled;
        }

        /// `KairosExecutorL2`'s constructor parameters.
        function executorArgs(address owner, address aavePool, uint16[] ids, Protocol[] protocols);

        event ArbExecuted(
            address indexed asset, uint256 flashloanAmount, uint256 premium, uint256 profit, uint256 l2GasUsed
        );
    }
}

/// Prints progress with the time since the test started: a fork fetches
/// state over the network as it goes, so slow steps are worth seeing.
fn progress(what: &str) {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let t = START.get_or_init(Instant::now).elapsed();
    eprintln!("[{:>6.1}s] {what}", t.as_secs_f64());
}

/// Anvil quotes the fork URL in its errors, and an RPC URL usually carries
/// an API key. Scrub it from every panic message so it never reaches a log.
fn hide_in_panics(url: String) {
    std::panic::set_hook(Box::new(move |info| {
        let msg = info.to_string().replace(&url, "<KAIROS_FORK_URL>");
        eprintln!("{msg}");
    }));
}

/// Sends `tx` and waits for its receipt.
///
/// The nonce is read from the node every time: the test rolls the fork back
/// with `anvil_revert`, and a nonce remembered from before a rollback is a
/// gap the transaction would wait behind forever. The wait is bounded so a
/// transaction that never mines fails the test instead of hanging it.
///
/// Fees are set from `eth_gasPrice`, which anvil answers itself. Left unset,
/// they would be estimated with `eth_feeHistory`, which anvil forwards to the
/// upstream node for blocks before the fork, and Alchemy refuses it there.
async fn send(provider: &DynProvider, tx: TransactionRequest) -> TransactionReceipt {
    let from = tx.from.expect("a sender");
    let nonce = provider.get_transaction_count(from).await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let tx = tx
        .nonce(nonce)
        .max_fee_per_gas(gas_price * 2)
        .max_priority_fee_per_gas(gas_price / 10);
    provider
        .send_transaction(tx)
        .await
        .unwrap()
        .with_timeout(Some(Duration::from_secs(120)))
        .get_receipt()
        .await
        .unwrap()
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `KairosExecutorL2`'s init code, built from the current source.
fn executor_init_code() -> Bytes {
    let out = Command::new("forge")
        .args(["inspect", "KairosExecutorL2", "bytecode"])
        .current_dir(root().join("contracts"))
        .output()
        .expect("forge on PATH");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// One run's world: the fork, its accounts, and the Kairos pieces.
struct Fork {
    _anvil: AnvilInstance,
    provider: DynProvider,
    profile: ChainProfile,
    config: StateConfig,
    /// Moves the market.
    trader: Address,
    /// Owns and operates the executor. Holds no tokens, like a fresh owner.
    owner: Address,
    executor: Address,
}

impl Fork {
    async fn start() -> Self {
        let url = std::env::var("KAIROS_FORK_URL")
            .expect("set KAIROS_FORK_URL to an archive RPC URL for Base");
        hide_in_panics(url.clone());
        progress("starting anvil");
        let anvil = Anvil::new()
            .fork(url)
            .fork_block_number(FORK_BLOCK)
            .timeout(120_000)
            .spawn();
        let keys: Vec<PrivateKeySigner> = anvil.keys()[..2]
            .iter()
            .map(|k| PrivateKeySigner::from(k.clone()))
            .collect();
        let (trader, owner) = (keys[0].address(), keys[1].address());
        let mut wallet = EthereumWallet::new(keys[0].clone());
        wallet.register_signer(keys[1].clone());
        let provider = ProviderBuilder::new()
            .wallet(wallet)
            .connect_http(anvil.endpoint_url())
            .erased();

        let profile = ChainProfile::load(root().join("config/chains/base.toml")).unwrap();
        let mut config = StateConfig::load(root().join("config/pools/base.toml")).unwrap();
        // A fork fetches every storage slot it reads, one request at a time,
        // and the loader reads every initialized tick in its window. One word
        // each side still covers about ±29% of price on the 0.05% V3 pool, far
        // more than any arb here moves it, at half the fetching.
        config.sync.tick_window_words = 1;
        // Only the WETH/USDC venues: the scenarios move that pair, and every
        // other pool would be fetched slot by slot for nothing.
        config.pools.retain(|p| FORK_POOLS.contains(&p.address));
        assert_eq!(
            config.pools.len(),
            FORK_POOLS.len(),
            "a fork pool left the config"
        );

        // Register exactly the protocol ids the pool list uses.
        let mut registry: Vec<_> = config
            .pools
            .iter()
            .map(|p| (p.protocol_id.0, p.kind.amm_kind() as u8))
            .collect();
        registry.sort();
        registry.dedup();
        let args = abi::executorArgsCall {
            owner,
            aavePool: profile.flash_loan.lender(),
            ids: registry.iter().map(|r| r.0).collect(),
            protocols: registry
                .iter()
                .map(|r| abi::Protocol {
                    kind: r.1,
                    router: Address::ZERO,
                    enabled: true,
                })
                .collect(),
        }
        .abi_encode();
        progress("deploying the executor");
        let deploy = TransactionRequest::default()
            .from(owner)
            .with_deploy_code([executor_init_code().as_ref(), &args[4..]].concat());
        let receipt = send(&provider, deploy).await;
        assert!(receipt.status(), "executor deployment reverted");
        let executor = receipt.contract_address.unwrap();

        Self {
            _anvil: anvil,
            provider,
            profile,
            config,
            trader,
            owner,
            executor,
        }
    }

    /// Sells `DUMP_BPS` of the Aerodrome pool's reserve of `token` into it.
    async fn dump(&self, token: Address) {
        let pool = abi::IAerodromePool::new(AERODROME, &self.provider);
        let (r0, r1, _) = pool.getReserves().call().await.unwrap().into();
        // token0 is WETH: 0x42… < 0x83….
        let reserve = if token == WETH { r0 } else { r1 };
        let amount = reserve * U256::from(DUMP_BPS) / U256::from(10_000);
        self.provider
            .anvil_deal_erc20(self.trader, token, amount)
            .await
            .unwrap();
        let out = pool.getAmountOut(amount, token).call().await.unwrap();

        let erc20 = abi::IERC20::new(token, &self.provider);
        let transfer = erc20.transfer(AERODROME, amount).from(self.trader);
        let transfer = send(&self.provider, transfer.into_transaction_request()).await;
        assert!(transfer.status());
        let (out0, out1) = if token == WETH {
            (U256::ZERO, out)
        } else {
            (out, U256::ZERO)
        };
        let swap = pool
            .swap(out0, out1, self.trader, Bytes::new())
            .from(self.trader);
        let swap = send(&self.provider, swap.into_transaction_request()).await;
        assert!(swap.status());
    }

    /// Every pool in the pool list, loaded at `block`.
    async fn snapshot(&self, block: u64) -> StateSnapshot {
        let loader = PoolLoader::new(
            self.provider.clone(),
            self.profile.multicall3,
            self.config.sync.tick_window_words,
        );
        let pools = loader.load(&self.config.pools, block).await.unwrap();
        let tiers = self.config.pools.iter().map(|p| p.tier);
        StateSnapshot::from_pools(1, block, pools.into_iter().zip(tiers))
    }

    async fn fees(&self) -> (ChainFees, FlashLoanFee) {
        let reader = FeeReader::new(self.provider.clone(), &self.profile);
        (
            reader.read().await.unwrap(),
            reader.read_flash_loan_fee().await.unwrap(),
        )
    }

    async fn weth_of(&self, who: Address) -> U256 {
        abi::IERC20::new(WETH, &self.provider)
            .balanceOf(who)
            .call()
            .await
            .unwrap()
    }
}

/// What one opportunity did in each of the three stages.
#[derive(Debug)]
struct Check {
    route: String,
    borrowed: U256,
    detected_profit: U256,
    simulated_profit: U256,
    executed_profit: U256,
    detected_premium: U256,
    charged_premium: U256,
    simulated_gas: u64,
    executed_gas: u64,
}

impl Check {
    /// One line per stage, printed as soon as the check finishes.
    fn report(&self) {
        eprintln!(
            "    route     {} borrowing {} wei",
            self.route, self.borrowed
        );
        eprintln!(
            "    profit    detected {}  simulated {}  executed {}",
            self.detected_profit, self.simulated_profit, self.executed_profit
        );
        eprintln!(
            "    premium   detected {}  charged {}",
            self.detected_premium, self.charged_premium
        );
        eprintln!(
            "    gas       simulated {}  executed {}",
            self.simulated_gas, self.executed_gas
        );
    }
}

/// Simulates `opportunity` at `block`, then executes it for real.
async fn check(
    fork: &Fork,
    snap: &StateSnapshot,
    opportunity: &ArbOpportunity,
    flash: FlashLoanFee,
) -> Check {
    let route = Route::from_opportunity(snap, opportunity).unwrap();
    assert_eq!(route.flashloan_token(), WETH);
    let simulator = Simulator::new(fork.provider.clone(), &fork.profile);
    progress("  simulating");
    let sim = simulator
        .simulate(&route, BlockId::number(snap.block()))
        .await
        .unwrap();
    assert!(
        sim.success,
        "{}: simulation reverted: {:?}",
        opportunity.id, sim.revert_reason
    );

    progress("  executing");
    let before = fork.weth_of(fork.owner).await;
    let input = execute_arb_calldata(
        route.steps(),
        WETH,
        route.flashloan_amount(),
        U256::from(1),
        U256::MAX,
    );
    let tx = TransactionRequest::default()
        .from(fork.owner)
        .to(fork.executor)
        // A fixed limit skips eth_estimateGas: fewer round trips to the fork.
        .gas_limit(3_000_000)
        .input(input.into());
    let receipt = send(&fork.provider, tx).await;
    assert!(receipt.status(), "{}: executeArb reverted", opportunity.id);
    let event = receipt
        .inner
        .logs()
        .iter()
        .find_map(|l| l.log_decode::<abi::ArbExecuted>().ok())
        .expect("ArbExecuted")
        .inner
        .data;

    let check = Check {
        route: opportunity
            .hops
            .iter()
            .map(|h| format!("{:?}", h.kind))
            .collect::<Vec<_>>()
            .join(" > "),
        borrowed: route.flashloan_amount(),
        detected_profit: opportunity.total_profit_wei,
        simulated_profit: sim.profit,
        executed_profit: fork.weth_of(fork.owner).await - before,
        detected_premium: flash.premium(route.flashloan_amount()),
        charged_premium: event.premium,
        simulated_gas: sim.gas_used,
        executed_gas: receipt.gas_used,
    };
    check.report();
    check
}

/// Moves the Aerodrome pool by selling `token` into it, then checks every
/// opportunity that opens.
async fn scenario(fork: &Fork, token: Address) -> Vec<Check> {
    let start = fork.provider.anvil_snapshot().await.unwrap();
    progress(&format!("selling {token} on Aerodrome"));
    fork.dump(token).await;
    let block = fork.provider.get_block_number().await.unwrap();
    progress("loading pools");
    let snap = fork.snapshot(block).await;
    progress("reading fees");
    let (fees, flash) = fork.fees().await;
    let changed: Vec<_> = snap.changed_since(0).collect();
    let detector = Detector::new(DetectorConfig::default(), &fork.profile);
    let found = detector.detect(&snap, &changed, &fees, flash);
    assert!(
        !found.is_empty(),
        "no opportunity after selling {token} on Aerodrome"
    );

    // Charging a 10% premium must kill every one of them.
    let prohibitive = FlashLoanFee::from_bps(1_000).unwrap();
    assert!(
        detector
            .detect(&snap, &changed, &fees, prohibitive)
            .is_empty()
    );

    let mut checks = Vec::new();
    for o in &found {
        let id = fork.provider.anvil_snapshot().await.unwrap();
        progress(&format!("checking {}", o.id));
        checks.push(check(fork, &snap, o, flash).await);
        assert!(fork.provider.anvil_revert(id).await.unwrap());
    }
    assert!(fork.provider.anvil_revert(start).await.unwrap());
    checks
}

fn rel(a: U256, b: U256) -> f64 {
    let (a, b) = (f64::from(a), f64::from(b));
    (a - b).abs() / b.max(1.0)
}

#[tokio::test]
#[ignore = "needs anvil, forge and KAIROS_FORK_URL"]
async fn detector_simulator_and_executor_agree_on_a_fork() {
    let fork = Fork::start().await;
    let mut checks = scenario(&fork, WETH).await;
    checks.extend(scenario(&fork, USDC).await);

    for c in &checks {
        assert_eq!(c.executed_profit, c.simulated_profit, "{c:#?}");
        assert_eq!(c.charged_premium, c.detected_premium, "{c:#?}");
        assert!(rel(c.detected_profit, c.simulated_profit) < 1e-3, "{c:#?}");
        // The simulator measures gas before refunds, which is what a gas
        // limit must cover; the receipt reports it after. Refunds are capped
        // at a fifth of the gas used (EIP-3529), so the simulated figure must
        // lie between the receipt's and 5/4 of it.
        assert!(c.simulated_gas >= c.executed_gas, "{c:#?}");
        assert!(c.simulated_gas * 4 <= c.executed_gas * 5, "{c:#?}");
    }
}
