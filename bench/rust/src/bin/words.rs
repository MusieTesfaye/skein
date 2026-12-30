use std::collections::HashMap;
fn main() {
    let mut x: i64 = 1;
    let mut counts: HashMap<String, i64> = HashMap::new();
    for _ in 0..3_000_000 {
        x = (x * 1103515245 + 12345) % 2147483648;
        let word = format!("w{}", (x / 65536) % 20000);
        *counts.entry(word).or_insert(0) += 1;
    }
    let mut words: Vec<String> = counts.keys().cloned().collect();
    words.sort_unstable();
    let mut sum = 0;
    for (i, w) in words.iter().enumerate() {
        sum = (sum * 31 + counts[w] * i as i64) % 1000003;
    }
    println!("{} {} {}", words.len(), words[100], sum);
}
