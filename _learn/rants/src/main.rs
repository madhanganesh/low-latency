#![allow(unused)]

use std::time::Duration;

fn main() {
    let mut lat: Vec<Duration> = [
        14_459, 6_834, 9_167, 6_625, 6_500, 9_208, 7_959, 8_125, 7_041, 6_875, 5_750,
    ]
    .into_iter()
    .map(Duration::from_nanos)
    .collect();

    lat.sort();
    let pct = |q: f64| lat[((lat.len() - 1) as f64 * q) as usize];
    let slow = lat
        .iter()
        .filter(|d| **d > Duration::from_millis(1))
        .count();
    println!(
        "{:<16} {:>7} {:>9} {:>9} {:>9} {:>9}   {}",
        "dummy",
        lat.len(),
        show(pct(0.5)),
        show(pct(0.9)),
        show(pct(0.99)),
        show(*lat.last().unwrap()),
        slow
    );
}

fn show(d: Duration) -> String {
    if d >= Duration::from_millis(1) {
        format!("{:.1} ms", d.as_secs_f64() * 1e3)
    } else {
        format!("{:.1} µs", d.as_secs_f64() * 1e6)
    }
}
