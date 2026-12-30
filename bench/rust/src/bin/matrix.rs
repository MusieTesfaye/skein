// Multiplies matrices of 300 by 300, 5 times.
fn mul(a: &Vec<Vec<f64>>, b: &Vec<Vec<f64>>, n: usize) -> Vec<Vec<f64>> {
    let mut c = vec![];
    for i in 0..n {
        let mut r = vec![];
        for j in 0..n {
            let mut s = 0.0;
            for k in 0..n {
                s += a[i][k] * b[k][j];
            }
            r.push(s);
        }
        c.push(r);
    }
    c
}
fn main() {
    let n = 300;
    let a: Vec<Vec<f64>> = (0..n)
        .map(|i| (0..n).map(|j| (i * j % 7) as f64).collect())
        .collect();
    let mut c = a.clone();
    for _ in 0..5 {
        c = mul(&a, &a, n);
    }
    println!("{}", c[17][33]);
}
