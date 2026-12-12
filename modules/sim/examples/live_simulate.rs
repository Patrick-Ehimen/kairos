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
//!
//! RPC cost: one `eth_call` per simulation, plus the detector's own usage.
//! Only the best opportunity per snapshot is simulated.
//!
//! ```sh
//! KAIROS_WS_URL=wss://… cargo run -p kairos-sim --example live_simulate -- [seconds] [chain]
//! ```

use std::path::PathBuf;
use std::time::Duration;

use alloy::eips::BlockId;
use alloy::primitives::U256;
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use kairos_core::{ChainProfile, GasModel, KairosError, Result};
use kairos_detector::{Detector, DetectorConfig};
use kairos_dex::Pool;
use kairos_sim::{Route, Simulator};
use kairos_state::{FeeReader, StateConfig, StateSnapshot, StateSync};
use tokio::time::{Instant, timeout};
use tracing_subscriber::EnvFilter;

/// How often gas fees and the flash-loan premium are re-read.
const FEE_REFRESH: Duration = Duration::from_secs(60);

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
        let Some(best) = detector
            .detect(&snap, &changed, &fees, flash_loan)
            .into_iter()
            .next()
        else {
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
    Ok(())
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
