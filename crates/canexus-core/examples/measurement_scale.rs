//! Synthetic, unpaced ADR-008 routing benchmark. No hardware or disk writer.
use canexus_core::measurement::{
    history::HistorySample,
    service::{ConsumerId, ConsumerRequest, Limits, OverflowPolicy, Service},
    subscriptions::{Capabilities, DeliveryMode, Request, RequestedRate},
};
use std::{num::NonZeroU32, time::Instant};

#[derive(Clone, Copy, PartialEq, Debug)]
struct Sample(u64, u64);
impl HistorySample for Sample {
    fn time(&self) -> f64 {
        self.0 as f64
    }
    fn is_valid(&self) -> bool {
        true
    }
}

fn main() {
    for count in [100usize, 1000, 10000] {
        run(count);
    }
}

fn run(count: usize) {
    let mut service = Service::new(Limits {
        max_acquisitions: count,
        max_subscriptions: count * 4,
        history_bytes: 128 * 1024 * 1024,
        history_per_series: 16,
        delivery_bytes: 32 * 1024 * 1024,
        every_sample_capacity: 8,
    })
    .unwrap();
    let rate = |i: usize| NonZeroU32::new([10, 100, 1000][i % 3]).unwrap();
    let requests = |extra: bool| {
        (0..count)
            .flat_map(|i| {
                (0..if extra { 4 } else { 3 }).map(move |owner| ConsumerRequest {
                    request: Request {
                        // Recorder, slow EverySample client, then latest-value widgets.
                        owner: match owner {
                            0 => ConsumerId::Recorder(0),
                            1 => ConsumerId::Other(1),
                            n => ConsumerId::Widget(n),
                        },
                        key: i,
                        rate: RequestedRate::Exact(rate(i)),
                        delivery: if owner < 2 {
                            DeliveryMode::EverySample
                        } else {
                            DeliveryMode::Latest
                        },
                        delivery_hz: None,
                    },
                    overflow: if owner == 0 {
                        OverflowPolicy::FailClosed
                    } else {
                        OverflowPolicy::ReportGap
                    },
                })
            })
            .collect()
    };
    let caps = |i: &usize| {
        Some(Capabilities {
            passive: false,
            daq: vec![rate(*i)],
            polling: vec![],
            max_acquisitions: 1,
        })
    };
    let start = Instant::now();
    service.replace(requests(false), caps, |_| true).unwrap();
    let plan = start.elapsed();
    let start = Instant::now();
    for extra in [true, false, true, false] {
        service
            .replace(requests(extra), caps, |_| {
                panic!("churn changed physical plan")
            })
            .unwrap();
    }
    let churn = start.elapsed();
    let ids: Vec<_> = service
        .registry()
        .subscriptions()
        .iter()
        .map(|s| s.id)
        .collect();
    let routes: Vec<_> = ids
        .as_chunks::<3>()
        .0
        .iter()
        .map(|s| service.route(s[0]).unwrap())
        .collect();
    let mut histogram = [0u64; 4096];
    let start = Instant::now();
    for tick in 0..1000u64 {
        for (i, &route) in routes.iter().enumerate() {
            if !tick.is_multiple_of(1000 / u64::from(rate(i).get())) {
                continue;
            }
            let sample = Sample(tick, i as u64);
            let before = Instant::now();
            let now = start.elapsed().as_nanos() as u64;
            assert!(service.publish(route, &i, sample, now));
            assert_eq!(service.take(ids[i * 3], now), Some(sample));
            let bucket = (before.elapsed().as_nanos() / 100).min(4095) as usize;
            histogram[bucket] += 1;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let metrics = service.metrics();
    let percentile = |p: u64| {
        let mut total = 0;
        for (i, n) in histogram.iter().enumerate() {
            total += n;
            if total * 100 >= metrics.received * p {
                return i;
            }
        }
        unreachable!()
    };
    let mut lost = 0;
    let mut peak = 0;
    let mut delivered = 0;
    for group in ids.as_chunks::<3>().0 {
        let healthy = service.delivery_status(group[0]).unwrap();
        assert!(!healthy.failed && healthy.lost == 0);
        delivered += healthy.delivered;
        let slow = service.delivery_status(group[1]).unwrap();
        lost += slow.lost;
        peak = peak.max(slow.peak_pending);
        assert!(service.delivery_status(group[2]).unwrap().pending <= 1);
    }
    assert_eq!(delivered, metrics.received);
    let observed = routes
        .iter()
        .take(3)
        .map(|r| service.route_status(*r).unwrap().observed_hz)
        .collect::<Vec<_>>();
    println!("objects={count} samples={} samples_s={:.0} plan_ms={:.3} churn4_ms={:.3} p50_p95_p99_100ns_bins={:?} overflow_bin_count={} slow_loss={lost} slow_peak={peak} recorder_input_loss=0 evictions={} configured_hz=[10,100,1000] host_observed_first_three_hz={observed:?}",metrics.received,metrics.received as f64/elapsed,plan.as_secs_f64()*1000.,churn.as_secs_f64()*1000.,[percentile(50),percentile(95),percentile(99)],histogram[4095],metrics.history_evictions);
}
