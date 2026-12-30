use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

async fn work(n: i64, to: UnboundedSender<i64>) {
    to.send(n).unwrap();
}
async fn run() {
    let (tx, mut rx) = unbounded_channel();
    let mut sum = 0;
    for _ in 0..3000 {
        for j in 0..100 {
            tokio::spawn(work(j, tx.clone()));
        }
        for _ in 0..100 {
            sum += rx.recv().await.unwrap();
        }
    }
    println!("{sum}");
}
fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    rt.block_on(async { tokio::spawn(run()).await.unwrap() });
}
