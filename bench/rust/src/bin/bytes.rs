// Fills 20 MB with bytes and changes each of them 5 times.
fn main() {
    let mut b: Vec<u8> = vec![];
    for i in 0..20000000u32 {
        b.push(i as u8);
    }
    for _ in 0..5 {
        for i in 0..b.len() {
            b[i] ^= 90;
        }
    }
    println!("{}", b[7]);
}
