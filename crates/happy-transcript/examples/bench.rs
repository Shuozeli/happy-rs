//! cargo run --release --example bench -- <transcript.jsonl>
use std::time::Instant;
fn main() {
    let path = std::env::args().nth(1).expect("path");
    let mut t = happy_transcript::DedupTailer::new(&path);
    let start = Instant::now();
    t.skip_existing().unwrap(); let n = 0;
    let first = start.elapsed();
    let start = Instant::now();
    for _ in 0..6 { t.poll().unwrap(); }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let hwm = status.lines().find(|l| l.starts_with("VmHWM")).unwrap_or("");
    let rss = status.lines().find(|l| l.starts_with("VmRSS")).unwrap_or("");
    println!("entries={n} first_read={first:?} 6_idle_polls={:?} {hwm} {rss}", start.elapsed());
}
