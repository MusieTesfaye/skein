// Builds a text of 200,000 parts, splits it and searches in each, 20 times.
use std::fmt::Write;
fn main() {
    let mut total = 0;
    for _ in 0..20 {
        let mut s = String::new();
        for i in 0..200000 {
            write!(s, "item {i}, ").unwrap();
        }
        let parts: Vec<String> = s.split(", ").map(String::from).collect();
        total += s.len() + parts.len();
        for p in &parts {
            if p.contains("99") {
                total += 1;
            }
        }
    }
    println!("{total}");
}
