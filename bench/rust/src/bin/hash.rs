// Hashes 10 MB with FNV-1a in 64 bits.
fn main() {
    let s = "systems programming!".repeat(500000);
    let mut h = 0xcbf29ce484222325u64;
    for b in s.bytes() {
        h = (h ^ b as u64).wrapping_mul(1099511628211);
    }
    println!("{}", h as i64);
}
