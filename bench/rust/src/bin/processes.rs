use std::time::Instant;
use tokio::sync::oneshot::{channel, Receiver, Sender};

async fn relay(input: Receiver<i64>, next: Sender<i64>) {
    let _ = next.send(input.await.unwrap() + 1);
}
async fn run() {
    let start = Instant::now();
    let (mut next, last) = channel();
    for _ in 0..100_000 {
        let (tx, rx) = channel();
        tokio::spawn(relay(rx, next));
        next = tx;
    }
    let mid = Instant::now();
    let _ = next.send(0);
    let n = last.await.unwrap();
    println!("{n} hops, spawn {} ms, ring {} ms", (mid - start).as_millis(), mid.elapsed().as_millis());
}
fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    rt.block_on(async { tokio::spawn(run()).await.unwrap() });
}
