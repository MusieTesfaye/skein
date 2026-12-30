use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

async fn echoer(mut input: UnboundedReceiver<i64>, to: UnboundedSender<i64>) {
    while let Some(n) = input.recv().await {
        let _ = to.send(n);
    }
}
async fn run() {
    let (tx, input) = unbounded_channel();
    let (to, mut rx) = unbounded_channel();
    tokio::spawn(echoer(input, to));
    let mut sum = 0;
    for _ in 0..1_000_000 {
        tx.send(1i64).unwrap();
        sum += rx.recv().await.unwrap();
    }
    println!("{sum}");
}
fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    rt.block_on(async { tokio::spawn(run()).await.unwrap() });
}
