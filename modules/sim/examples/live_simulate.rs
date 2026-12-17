//! Shadow-mode check of the detector against simulation on a live node.
//! Never submits anything.
//!
//! 1. **Probe**: once state is loaded, simulates every two-pool cycle through
//!    the wrapped native token at a small size. Such a cycle normally loses
//!    money, so the expected outcome is `InsufficientProfit`: it shows the
//!    executor could trade every pool, borrow, and repay. Any other revert
//!    points at a pool the executor cannot handle.
//! 2. **Shadow**: then, for each new snapshot, simulates the detector's best
//!    opportunity at the block it was found on and prints the estimate next
//!    to the simulated result.
//! 3. **Near misses**: for a snapshot with no opportunity, records the cycle
//!    that came closest and where it fell short (no spot edge, below the
//!    flash-loan premium, below gas, below the minimum profit). Prints the
//!    closest of each minute, and a tally at the end. When the premium is
//!    what stopped it, detection runs again with a zero-fee loan, to show
//!    what a fee-free lender would have made. With `KAIROS_NEAR_MISS_CSV`
//!    set to a path, appends one row per snapshot.
//!
//! RPC cost: one `eth_call` per simulation, plus the detector's own usage.
//! Only the best opportunity per snapshot is simulated; near misses cost
//! nothing extra.
//!
//! ```sh
//! KAIROS_WS_URL=wss://… [KAIROS_NEAR_MISS_CSV=near_misses.csv] \
//!     cargo run -p kairos-sim --example live_simulate -- [seconds] [chain]
//! ```

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use alloy::eips::BlockId;
use alloy::primitives::U256;
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use kairos_core::{ChainProfile, FlashLoanFee, GasModel, KairosError, Result};
use kairos_detector::{Detector, DetectorConfig, NearMiss, Shortfall};
use kairos_dex::Pool;
use kairos_sim::{Route, Simulator};
use kairos_state::{FeeReader, StateConfig, StateSnapshot, StateSync};
use tokio::time::{Instant, timeout};
use tracing_subscriber::EnvFilter;

/// How often gas fees and the flash-loan premium are re-read.
const FEE_REFRESH: Duration = Duration::from_secs(60);

/// How often the closest near miss so far is printed.
const NEAR_MISS_EVERY: Duration = Duration::from_secs(60);

/// Probe size: 0.001 of the wrapped native token.
const PROBE_AMOUNT: U256 = U256::from_limbs([1_000_000_000_000_000, 0, 0, 0]);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();

    let mut args = std::env::args().skip(1);
    let seconds: u64 = args.next().map_or(60, |s| s.parse().expect("seconds"));
    let chain = args.next().unwrap_or_else(|| "base".into());
    let url = std::env::var("KAIROS_WS_URL").expect("set KAIROS_WS_URL to a WebSocket RPC URL");
    let rpc =
        |e: alloy::transports::TransportError| KairosError::NodeConnectionFailed(e.to_string());

    let config_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config");
    let profile = ChainProfile::load(config_dir.join(format!("chains/{chain}.toml")))?;
    let config = StateConfig::load(config_dir.join(format!("pools/{chain}.toml")))?;

    let provider = ProviderBuilder::new()
        .connect_ws(WsConnect::new(url))
        .await
        .map_err(rpc)?
        .erased();
    let chain_id = provider.get_chain_id().await.map_err(rpc)?;
    if chain_id != profile.chain_id {
        return Err(KairosError::ConfigError(format!(
            "node is on chain {chain_id}, profile {} expects {}",
            profile.name, profile.chain_id
        )));
    }

    let detector = Detector::new(DetectorConfig::default(), &profile);
    let simulator = Simulator::new(provider.clone(), &profile);
    let fee_reader = FeeReader::new(provider.clone(), &profile);
    let (sync, mut snapshots) = StateSync::new(provider.clone(), config, profile.multicall3);
    let task = tokio::spawn(sync.run());

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut fees = fee_reader.read().await?;
    let mut flash_loan = fee_reader.read_flash_loan_fee().await?;
    let mut fees_read_at = Instant::now();
    println!("fees: {fees:?}\nflash loan: {flash_loan:?}");

    let mut near_misses = NearMisses::new()?;
    let (mut last_seq, mut probed, mut simulated, mut confirmed) = (0, false, 0u64, 0u64);
    while let Ok(Ok(())) = timeout(
        deadline.saturating_duration_since(Instant::now()),
        snapshots.changed(),
    )
    .await
    {
        let snap = snapshots.borrow_and_update().clone();
        if !probed
            && snap
                .registry()
                .iter()
                .all(|p| !snap.is_syncing(&p.address()))
        {
            probe(&simulator, &snap, profile.wrapped_native).await;
            probed = true;
        }
        if fees_read_at.elapsed() >= FEE_REFRESH {
            fees = fee_reader.read().await?;
            flash_loan = fee_reader.read_flash_loan_fee().await?;
            fees_read_at = Instant::now();
        }

        let changed: Vec<_> = snap.changed_since(last_seq).collect();
        last_seq = snap.seq();
        near_misses.maybe_print(&snap);
        let Some(best) = detector
            .detect(&snap, &changed, &fees, flash_loan)
            .into_iter()
            .next()
        else {
            if let Some(m) = detector.near_miss(&snap, &changed, &fees, flash_loan) {
                // What a lender charging nothing would have allowed.
                let without_premium = (m.shortfall == Shortfall::BelowPremium)
                    .then(|| {
                        detector
                            .detect(&snap, &changed, &fees, FlashLoanFee::ZERO)
                            .into_iter()
                            .next()
                    })
                    .flatten();
                near_misses.record(m, without_premium.map(|o| o.net_profit_wei), &snap)?;
            }
            continue;
        };
        let route = Route::from_opportunity(&snap, &best)?;
        let block = BlockId::number(best.block_number);
        let r = simulator.simulate(&route, block).await?;
        simulated += 1;

        println!(
            "block {} {}\n  detector:  profit {} wei, gas {}, net {} wei",
            best.block_number, best.id, best.total_profit_wei, best.total_gas, best.net_profit_wei
        );
        if r.success && route.flashloan_token() == profile.wrapped_native {
            let fee = fees.fee(r.gas_used, r.unsigned_tx_size).total();
            let net = r.profit.checked_sub(fee);
            confirmed += u64::from(net.is_some());
            println!(
                "  simulated: profit {} wei, gas {}, net {}",
                r.profit,
                r.gas_used,
                net.map_or_else(
                    || format!("-{} wei (loss)", fee - r.profit),
                    |n| format!("{n} wei")
                ),
            );
        } else if r.success {
            println!(
                "  simulated: profit {} (raw {}), gas {}",
                r.profit,
                route.flashloan_token(),
                r.gas_used
            );
        } else {
            println!(
                "  simulated: reverted, {}",
                r.revert_reason.unwrap_or_default()
            );
        }
    }
    task.abort();
    println!(
        "{simulated} opportunities simulated, {confirmed} profitable after fees in simulation"
    );
    near_misses.summary(&snapshots.borrow());
    Ok(())
}

/// Near misses seen so far: a tally by shortfall, the closest of the current
/// window and of the whole run, and an optional CSV of every one.
struct NearMisses {
    by_shortfall: BTreeMap<&'static str, u64>,
    window: Option<NearMiss>,
    window_started: Instant,
    closest: Option<NearMiss>,
    /// Snapshots a zero-fee loan would have made profitable, and the best
    /// net profit among them.
    without_premium: (u64, U256),
    csv: Option<File>,
}

impl NearMisses {
    fn new() -> Result<Self> {
        let csv = match std::env::var_os("KAIROS_NEAR_MISS_CSV") {
            None => None,
            Some(path) => {
                let io =
                    |e: std::io::Error| KairosError::ConfigError(format!("near-miss CSV: {e}"));
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(io)?;
                if file.metadata().map_err(io)?.len() == 0 {
                    writeln!(
                        file,
                        "block,route,shortfall,spot_edge_bps,profit_wei,fee_wei,net_profit_wei,net_without_premium_wei"
                    )
                    .map_err(io)?;
                }
                println!("near misses: appending to {}", path.to_string_lossy());
                Some(file)
            }
        };
        Ok(Self {
            by_shortfall: BTreeMap::new(),
            window: None,
            window_started: Instant::now(),
            closest: None,
            without_premium: (0, U256::ZERO),
            csv,
        })
    }

    /// Records `m`. `without_premium` is the net profit the best cycle would
    /// have made with a zero-fee loan, if any.
    fn record(
        &mut self,
        m: NearMiss,
        without_premium: Option<U256>,
        snap: &StateSnapshot,
    ) -> Result<()> {
        *self.by_shortfall.entry(m.shortfall.label()).or_default() += 1;
        if let Some(net) = without_premium {
            self.without_premium.0 += 1;
            self.without_premium.1 = self.without_premium.1.max(net);
        }
        if let Some(file) = &mut self.csv {
            let (profit, fee, net) = match m.shortfall {
                Shortfall::BelowGas {
                    profit_wei,
                    fee_wei,
                } => (profit_wei.to_string(), fee_wei.to_string(), String::new()),
                Shortfall::BelowMinProfit { net_profit_wei } => {
                    (String::new(), String::new(), net_profit_wei.to_string())
                }
                _ => Default::default(),
            };
            writeln!(
                file,
                "{},{},{},{:.2},{profit},{fee},{net},{}",
                m.block_number,
                route(&m, snap),
                m.shortfall.label(),
                m.spot_edge_bps,
                without_premium.map(|n| n.to_string()).unwrap_or_default(),
            )
            .map_err(|e| KairosError::ConfigError(format!("near-miss CSV: {e}")))?;
        }
        for slot in [&mut self.window, &mut self.closest] {
            if slot.as_ref().is_none_or(|b| m.is_closer_than(b)) {
                *slot = Some(m.clone());
            }
        }
        Ok(())
    }

    /// Prints the window's closest near miss once the window has run its
    /// length, then starts a new window.
    fn maybe_print(&mut self, snap: &StateSnapshot) {
        if self.window_started.elapsed() < NEAR_MISS_EVERY {
            return;
        }
        if let Some(m) = self.window.take() {
            println!("closest in the last minute: {}", describe(&m, snap));
        }
        self.window_started = Instant::now();
    }

    fn summary(&self, snap: &StateSnapshot) {
        let total: u64 = self.by_shortfall.values().sum();
        println!(
            "{total} snapshots without an opportunity, by where the closest cycle fell short:"
        );
        for (label, n) in &self.by_shortfall {
            println!("  {label:16} {n}");
        }
        if let Some(m) = &self.closest {
            println!("closest of the run: {}", describe(m, snap));
        }
        let (n, best) = self.without_premium;
        println!(
            "with a zero-fee flash loan: {n} of them profitable after gas, best {} ETH",
            eth(best)
        );
    }
}

/// One line about a near miss: where it fell short, by how much, and the
/// route.
fn describe(m: &NearMiss, snap: &StateSnapshot) -> String {
    let gap = match m.shortfall {
        Shortfall::BelowGas {
            profit_wei,
            fee_wei,
        } => format!(
            ", profit {} ETH vs fee {} ETH",
            eth(profit_wei),
            eth(fee_wei)
        ),
        Shortfall::BelowMinProfit { net_profit_wei } => {
            format!(", net {} ETH", eth(net_profit_wei))
        }
        _ => String::new(),
    };
    format!(
        "block {} {}, spot edge {:+.2} bps{gap}, {}",
        m.block_number,
        m.shortfall.label(),
        m.spot_edge_bps,
        route(m, snap)
    )
}

/// The route as `Kind@0x1234…>Kind@0x5678…`.
fn route(m: &NearMiss, snap: &StateSnapshot) -> String {
    m.pools
        .iter()
        .map(|p| {
            let kind = snap
                .pool(p)
                .map_or_else(|| "?".to_string(), |pool| format!("{:?}", pool.kind()));
            format!("{kind}@{}", &p.to_string()[..8])
        })
        .collect::<Vec<_>>()
        .join(">")
}

fn eth(wei: U256) -> String {
    format!("{:.6}", f64::from(wei) / 1e18)
}

/// Simulates every two-pool cycle through `start` at [`PROBE_AMOUNT`].
async fn probe<P: Provider>(
    simulator: &Simulator<P>,
    snap: &StateSnapshot,
    start: alloy::primitives::Address,
) {
    let pools: Vec<_> = snap.registry().iter().collect();
    let block = BlockId::number(snap.block());
    println!("probe at block {}:", snap.block());
    for a in &pools {
        for b in &pools {
            if a.address() == b.address() || !a.tokens().contains(&start) {
                continue;
            }
            let Some(&other) = a.tokens().iter().find(|&&t| t != start) else {
                continue;
            };
            if !b.tokens().contains(&other) || !b.tokens().contains(&start) {
                continue;
            }
            let hops = [(a.address(), start, other), (b.address(), other, start)];
            let outcome = match Route::new(snap, &hops, PROBE_AMOUNT) {
                Err(e) => format!("not routable: {e}"),
                Ok(route) => match simulator.simulate(&route, block).await {
                    Err(e) => format!("call failed: {e}"),
                    Ok(r) if r.success => format!("profit {}, gas {}", r.profit, r.gas_used),
                    Ok(r) => format!(
                        "{}, gas {}",
                        r.revert_reason.unwrap_or_default(),
                        r.gas_used
                    ),
                },
            };
            println!(
                "  {:?} {} -> {:?} {}: {outcome}",
                a.kind(),
                a.address(),
                b.kind(),
                b.address()
            );
        }
    }
}
