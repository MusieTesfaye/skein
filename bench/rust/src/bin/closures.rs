// Filters, maps and adds up 1,000,000 numbers, 20 times.
fn main() {
    let l: Vec<i64> = (1..=1000000).collect();
    let mut n = 0;
    for k in 0..20 {
        let f: Vec<i64> = l.iter().copied().filter(|x| x % 3 == 0).collect();
        let m: Vec<i64> = f.iter().map(|x| x * 2 + k).collect();
        n += m.iter().sum::<i64>();
    }
    println!("{n}");
}
