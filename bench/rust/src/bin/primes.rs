// Finds the primes below 3,000,000 by division, on all processors.
use std::sync::Mutex;

fn is_prime(n: i64) -> bool {
    if n < 2 {
        return false;
    }
    let mut i = 2;
    while i * i <= n {
        if n % i == 0 {
            return false;
        }
        i += 1;
    }
    true
}
fn main() {
    const STEP: usize = 46875;
    let mut found = vec![false; 3_000_000];
    let parts = Mutex::new(found.chunks_mut(STEP).enumerate());
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().unwrap().get() {
            s.spawn(|| loop {
                let Some((k, part)) = parts.lock().unwrap().next() else { return };
                for (i, f) in part.iter_mut().enumerate() {
                    *f = is_prime((k * STEP + i) as i64);
                }
            });
        }
    });
    println!("{}", found.iter().filter(|f| **f).count());
}
