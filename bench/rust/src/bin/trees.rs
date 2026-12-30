// Makes trees of 65,535 nodes and counts them, 200 times. The leaves need no memory, as in the other programs.
struct Node(Option<Box<Node>>, Option<Box<Node>>);

fn make(d: i64) -> Option<Box<Node>> {
    if d == 0 { None } else { Some(Box::new(Node(make(d - 1), make(d - 1)))) }
}
fn check(t: &Option<Box<Node>>) -> i64 {
    match t {
        None => 1,
        Some(n) => check(&n.0) + check(&n.1) + 1,
    }
}
fn main() {
    let mut n = 0;
    for _ in 0..200 {
        n += check(&make(15));
    }
    println!("{n}");
}
