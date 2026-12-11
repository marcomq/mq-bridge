//! End-to-end latency of a `memory → memory` route under open-loop load.
//!
//! A producer thread sends one message at a time on a fixed schedule and stamps each with
//! its *scheduled* send time, so a stalled route can't hide its delay (no coordinated
//! omission). A collector thread reads the output and records `arrival - scheduled`.
//! Both spin on their own OS threads; the route gets the remaining cores.
//!
//! Run with: `cargo bench --bench route_latency_bench`
//! Env: `LAT_SECS` (measured seconds per run, default 5), `LAT_RATES` (msg/s, default
//! `1000,10000,100000`), `LAT_WORKERS` (tokio workers, default cores - 2), `LAT_JSON` (file to
//! write p50/p99 to, in the `customSmallerIsBetter` format of github-action-benchmark).

use mq_bridge::CanonicalMessage;
use mq_bridge::models::{Endpoint, Middleware, Route};
use std::hint::spin_loop;
use std::time::{Duration, Instant};

const WARMUP: Duration = Duration::from_secs(1);
/// Below this many samples p99.9 rests on fewer than 100 values above it.
const P999_MIN_SAMPLES: usize = 100_000;
/// A producer this late (p99, µs) was itself held up: the run measures the machine.
const GEN_LAG_LIMIT_US: f64 = 100.0;

struct Scenario {
    name: &'static str,
    concurrency: usize,
    input_middlewares: serde_json::Value,
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "c1",
            concurrency: 1,
            input_middlewares: serde_json::json!([]),
        },
        Scenario {
            name: "c10",
            concurrency: 10,
            input_middlewares: serde_json::json!([]),
        },
        Scenario {
            name: "c10+parallel(in)",
            concurrency: 10,
            input_middlewares: serde_json::json!([{ "id": "%{payload:t}" }, { "parallel": {} }]),
        },
    ]
}

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn spin_until(due: Instant) {
    while Instant::now() < due {
        spin_loop();
    }
}

/// Reads `n` back from the `{"t":n}` payload the producer wrote.
fn scheduled_offset(payload: &[u8]) -> u64 {
    std::str::from_utf8(&payload[5..payload.len() - 1])
        .ok()
        .and_then(|digits| digits.parse().ok())
        .expect("payload is {\"t\":n}")
}

fn percentile(sorted: &[u64], p: f64) -> f64 {
    let index = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1;
    sorted[index] as f64 / 1_000.0
}

/// What one run measured: the sorted latencies, the messages that never arrived, and the
/// producer's own p99 lag behind its schedule.
struct Measured {
    latencies: Vec<u64>,
    missing: usize,
    producer_lag_p99: f64,
}

async fn measure(run: usize, scenario: &Scenario, rate: u64, secs: u64) -> Measured {
    let in_topic = format!("latency_in_{run}");
    let out_topic = format!("latency_out_{run}");
    let total = (rate * (WARMUP.as_secs() + secs)) as usize;

    let mut input = Endpoint::new_memory(&in_topic, total);
    let middlewares: Vec<Middleware> =
        serde_json::from_value(scenario.input_middlewares.clone()).expect("middlewares parse");
    for middleware in middlewares {
        input = input.add_middleware(middleware);
    }
    let output = Endpoint::new_memory(&out_topic, total);
    let in_channel = input.channel().expect("memory channel");
    let out_channel = output.channel().expect("memory channel");
    let route = Route::new(input, output).with_concurrency(scenario.concurrency);
    let handle = route.run(&in_topic).await.expect("route starts");

    let period = Duration::from_nanos(1_000_000_000 / rate);
    let base = Instant::now() + Duration::from_millis(50);
    let producer = std::thread::spawn(move || {
        let mut lags = Vec::with_capacity(total);
        for i in 0..total as u32 {
            let offset = period * i;
            spin_until(base + offset);
            lags.push(Instant::now().duration_since(base + offset).as_nanos() as u64);
            let stamp = format!(r#"{{"t":{}}}"#, offset.as_nanos()).into_bytes();
            if in_channel
                .sender
                .send_blocking(vec![CanonicalMessage::new(stamp, None)])
                .is_err()
            {
                break;
            }
        }
        lags.sort_unstable();
        lags
    });
    let deadline = base + period * total as u32 + Duration::from_secs(5);
    let collector = std::thread::spawn(move || {
        let mut latencies = Vec::with_capacity(total);
        let mut received = 0;
        while received < total && Instant::now() < deadline {
            let Ok(batch) = out_channel.receiver.try_recv() else {
                spin_loop();
                continue;
            };
            let now = Instant::now();
            for message in batch {
                received += 1;
                let offset = scheduled_offset(&message.payload);
                let scheduled = base + Duration::from_nanos(offset);
                if offset >= WARMUP.as_nanos() as u64 {
                    latencies.push(now.saturating_duration_since(scheduled).as_nanos() as u64);
                }
            }
        }
        (latencies, total - received)
    });

    let lags = producer.join().expect("producer");
    let (mut latencies, missing) = collector.join().expect("collector");
    handle.stop().await;
    latencies.sort_unstable();
    Measured {
        latencies,
        missing,
        producer_lag_p99: percentile(&lags, 0.99),
    }
}

fn main() {
    let secs: u64 = env_or("LAT_SECS", 5);
    let rates: Vec<u64> = std::env::var("LAT_RATES")
        .unwrap_or_else(|_| "1000,10000,100000".into())
        .split(',')
        .filter_map(|r| r.trim().parse().ok())
        .collect();
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let workers: usize = env_or("LAT_WORKERS", cores.saturating_sub(2).max(1));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("runtime");

    println!("tokio workers: {workers}, measured {secs}s per run after {WARMUP:?} warm-up");
    println!(
        "{:<18} {:>8} {:>8} {:>9} {:>9} {:>9} {:>9} {:>8} {:>10}",
        "scenario",
        "rate/s",
        "n",
        "p50 µs",
        "p99 µs",
        "p99.9 µs",
        "max µs",
        "missing",
        "gen p99 µs"
    );
    let mut trend = Vec::new();
    let mut run = 0;
    for scenario in scenarios() {
        for &rate in &rates {
            run += 1;
            let Measured {
                latencies,
                missing,
                producer_lag_p99,
            } = runtime.block_on(measure(run, &scenario, rate, secs));
            if latencies.is_empty() {
                println!(
                    "{:<18} {rate:>8} no samples, missing {missing}",
                    scenario.name
                );
                continue;
            }
            let p999 = percentile(&latencies, 0.999);
            let p999 = if latencies.len() < P999_MIN_SAMPLES {
                format!("({p999:.1})")
            } else {
                format!("{p999:.1}")
            };
            println!(
                "{:<18} {rate:>8} {:>8} {:>9.1} {:>9.1} {:>9} {:>9.1} {missing:>8} {producer_lag_p99:>10.1}{}",
                scenario.name,
                latencies.len(),
                percentile(&latencies, 0.5),
                percentile(&latencies, 0.99),
                p999,
                *latencies.last().unwrap() as f64 / 1_000.0,
                if producer_lag_p99 > GEN_LAG_LIMIT_US {
                    " !"
                } else {
                    ""
                },
            );
            if producer_lag_p99 > GEN_LAG_LIMIT_US {
                continue;
            }
            for (label, p) in [("p50", 0.5), ("p99", 0.99)] {
                trend.push(serde_json::json!({
                    "name": format!("{} {rate}/s {label}", scenario.name),
                    "unit": "µs",
                    "value": percentile(&latencies, p),
                }));
            }
        }
    }
    if let Ok(path) = std::env::var("LAT_JSON") {
        std::fs::write(&path, serde_json::to_vec_pretty(&trend).expect("json")).expect("LAT_JSON");
    }
    println!("p99.9 in parentheses: fewer than {P999_MIN_SAMPLES} samples, not reliable.");
    println!(
        "gen p99: how late the producer itself sent; `!` above {GEN_LAG_LIMIT_US} µs: the machine \
         held the load back, so the row is left out of LAT_JSON."
    );
}
