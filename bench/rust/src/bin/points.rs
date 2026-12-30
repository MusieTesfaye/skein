// Makes 3,000,000 structs of two small numbers and adds them up.
struct P {
    x: i32,
    y: i32,
}
fn main() {
    let mut l = vec![];
    for i in 0..3000000 {
        l.push(P { x: i, y: 1 });
    }
    let n: i64 = l.iter().map(|p| (p.x + p.y) as i64).sum();
    println!("{n}");
}
