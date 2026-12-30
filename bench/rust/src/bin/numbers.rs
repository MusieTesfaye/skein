// Counts 5,000,000 numbers in a map with 200,000 keys.
use std::collections::HashMap;
fn main() {
    let mut m: HashMap<i64, i64> = HashMap::new();
    let mut x: i64 = 1;
    for _ in 0..5000000 {
        x = (x * 1103515245 + 12345) & 2147483647;
        *m.entry(x % 200000).or_insert(0) += 1;
    }
    let mut n = 0;
    for (k, v) in &m {
        n ^= k * v;
    }
    println!("{} {}", m.len(), n);
}
