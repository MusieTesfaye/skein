fn main() {
    let mut x: i64 = 1;
    let mut a: Vec<i64> = Vec::new();
    for _ in 0..2_000_000 {
        x = (x * 1103515245 + 12345) % 2147483648;
        a.push(x);
    }
    a.sort_unstable();
    let mut sum = 0;
    for (i, v) in a.iter().enumerate() {
        sum = (sum * 31 + v * (i as i64 % 7)) % 1000003;
    }
    println!("{sum}");
}
