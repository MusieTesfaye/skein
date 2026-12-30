package main

import "fmt"

func mul(a, b [][]float64, n int) [][]float64 {
	var c [][]float64
	for i := 0; i < n; i++ {
		var r []float64
		for j := 0; j < n; j++ {
			s := 0.0
			for k := 0; k < n; k++ {
				s += a[i][k] * b[k][j]
			}
			r = append(r, s)
		}
		c = append(c, r)
	}
	return c
}
func main() {
	n := 300
	var a [][]float64
	for i := 0; i < n; i++ {
		var r []float64
		for j := 0; j < n; j++ {
			r = append(r, float64(i*j%7))
		}
		a = append(a, r)
	}
	c := a
	for k := 0; k < 5; k++ {
		c = mul(a, a, n)
	}
	fmt.Println(c[17][33])
}
