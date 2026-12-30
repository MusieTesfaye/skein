// Looks at each character of a text of 9 MB, 5 times.
fn main() {
    let t = "The quick brown fox, jumps over 13 lazy dogs. ".repeat(200000);
    let s = t.as_bytes();
    let (mut w, mut inw, mut d, mut u) = (0i64, false, 0i64, 0i64);
    for _ in 0..5 {
        for i in 0..s.len() {
            let c = s[i];
            if c >= b'0' && c <= b'9' {
                d += 1;
            }
            if c >= b'A' && c <= b'Z' {
                u += 1;
            }
            if c == b' ' || c == b'.' || c == b',' {
                inw = false;
            } else if !inw {
                inw = true;
                w += 1;
            }
        }
    }
    println!("{w} {d} {u}");
}
