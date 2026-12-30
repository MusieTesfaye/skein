// Sorts 1,000,000 structs by a text in them, 5 times.
#[derive(Clone)]
struct P {
    id: i64,
    name: String,
    v: f64,
}
fn main() {
    let mut l: Vec<P> = Vec::new();
    for i in 0..1000000i64 {
        l.push(P {
            id: i,
            name: format!("name{}", i % 1000),
            v: i as f64 * 0.5,
        });
    }
    let mut s = 0.0;
    for _ in 0..5 {
        let mut q: Vec<&P> = l.iter().collect();
        q.sort_by(|a, b| a.name.cmp(&b.name));
        s += q[0].v + (q[1].id * 0) as f64;
        for p in &mut l {
            p.v += 1.0;
        }
    }
    println!("{s}");
}
