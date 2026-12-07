//! Three ways to send 10,000 orders/s to an exchange that freezes for 50 ms.
//!
//! The "exchange" is a thread; orders reach it through a small queue that blocks when full,
//! the way a socket blocks once its buffer is full. Latency = ack received - t0.
//! The only difference between the senders is when they send and what they use as t0.
#![allow(unused)]

use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const RATE: u64 = 10_000; // orders per second -> one every 100 µs
const RUN_FOR: Duration = Duration::from_secs(1);
const FREEZE_AT: Duration = Duration::from_millis(500);
const FREEZE_FOR: Duration = Duration::from_millis(50);
// Small on purpose so the freeze fills it fast. A real socket buffer holds thousands of
// orders, so it takes a longer freeze to fill, but then the effect is the same.
const QUEUE_SIZE: usize = 10;

struct Order {
    t0: Instant, // the time latency is measured from
}

// ---------------------------------------------------------------------------------------------
// 1. Wait for each ack before sending the next order.
fn wait_for_ack(
    orders: SyncSender<Order>,
    acks: Receiver<Instant>,
    start: Instant,
) -> Vec<Duration> {
    let gap = Duration::from_secs(1) / RATE as u32;
    let mut latencies = Vec::new();
    while start.elapsed() < RUN_FOR {
        thread::sleep(gap);
        orders.send(Order { t0: Instant::now() }).unwrap();
        let t0 = acks.recv().unwrap(); // <- stuck here while the exchange is frozen
        latencies.push(t0.elapsed());
    }
    latencies
}

// 2. Your idea: sleep a fixed gap, send, repeat. Never waits for acks.
fn sleep_then_send(orders: SyncSender<Order>, start: Instant) {
    let gap = Duration::from_secs(1) / RATE as u32;
    while start.elapsed() < RUN_FOR {
        thread::sleep(gap); // <- the OS often wakes us late, and every delay adds up
        orders.send(Order { t0: Instant::now() }).unwrap(); // <- blocks when the queue is full;
    } //    orders that "should" have gone out meanwhile are never sent
}

// 3. Timetable: order k is due at start + k/RATE. Send each at its due time, stamped with it.
fn timetable(orders: SyncSender<Order>, start: Instant) {
    let total = RATE * RUN_FOR.as_secs();
    for k in 0..total {
        let due = start + Duration::from_nanos(k * 1_000_000_000 / RATE);
        while Instant::now() < due {
            std::hint::spin_loop(); // wait precisely (returns at once if we are already late)
        }
        orders.send(Order { t0: due }).unwrap(); // t0 = PLANNED time, so being late counts
    }
}
// ---------------------------------------------------------------------------------------------

/// Acks every order; freezes once.
fn fake_exchange(orders: Receiver<Order>, acks: Sender<Instant>, start: Instant) {
    let mut frozen_once = false;
    for order in orders {
        if !frozen_once && start.elapsed() >= FREEZE_AT {
            frozen_once = true;
            thread::sleep(FREEZE_FOR); // stops reading: the queue fills, then senders block
        }
        let _ = acks.send(order.t0);
    }
}

/// Collects acks on a separate thread, so receiving never slows down sending.
fn collect(acks: Receiver<Instant>) -> thread::JoinHandle<Vec<Duration>> {
    thread::spawn(move || acks.iter().map(|t0| t0.elapsed()).collect())
}

fn run(name: &str) -> Vec<Duration> {
    let (orders, order_rx) = mpsc::sync_channel(QUEUE_SIZE);
    let (ack_tx, acks) = mpsc::channel();
    let start = Instant::now();
    thread::spawn(move || fake_exchange(order_rx, ack_tx, start));

    match name {
        "wait for ack" => wait_for_ack(orders, acks, start),
        "sleep then send" => {
            let c = collect(acks);
            sleep_then_send(orders, start);
            c.join().unwrap()
        }
        _ => {
            let c = collect(acks);
            timetable(orders, start);
            c.join().unwrap()
        }
    }
}

fn main() {
    println!(
        "Target: {RATE} orders/s for {RUN_FOR:?}. The exchange freezes ONCE, {FREEZE_AT:?} into the run, for {FREEZE_FOR:?}.\n"
    );
    println!(
        "sender              sent       p50       p90       p99       max   orders that felt the freeze (> 1 ms)"
    );
    for name in ["wait for ack", "sleep then send", "timetable"] {
        let mut lat = run(name);
        lat.sort();
        let pct = |q: f64| lat[((lat.len() - 1) as f64 * q) as usize];
        let slow = lat
            .iter()
            .filter(|d| **d > Duration::from_millis(1))
            .count();
        println!(
            "{:<16} {:>7} {:>9} {:>9} {:>9} {:>9}   {}",
            name,
            lat.len(),
            show(pct(0.5)),
            show(pct(0.9)),
            show(pct(0.99)),
            show(*lat.last().unwrap()),
            slow
        );
    }
}

fn show(d: Duration) -> String {
    if d >= Duration::from_millis(1) {
        format!("{:.1} ms", d.as_secs_f64() * 1e3)
    } else {
        format!("{:.1} µs", d.as_secs_f64() * 1e6)
    }
}
