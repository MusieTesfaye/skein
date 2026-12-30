fn main() {
    let n: usize = 20_000_000;
    let mut composite: Vec<bool> = Vec::new();
    for _ in 0..=n {
        composite.push(false);
    }
    let mut count = 0;
    for i in 2..=n {
        if !composite[i] {
            count += 1;
            let mut j = i * i;
            while j <= n {
                composite[j] = true;
                j += i;
            }
        }
    }
    println!("{count}");
}
