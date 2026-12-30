package main

import "fmt"

func filter(l []int, f func(int) bool) []int {
	var out []int
	for _, x := range l {
		if f(x) {
			out = append(out, x)
		}
	}
	return out
}
func apply(l []int, f func(int) int) []int {
	out := make([]int, len(l))
	for i, x := range l {
		out[i] = f(x)
	}
	return out
}
func main() {
	l := make([]int, 1000000)
	for i := range l {
		l[i] = i + 1
	}
	n := 0
	for k := 0; k < 20; k++ {
		for _, x := range apply(filter(l, func(x int) bool { return x%3 == 0 }), func(x int) int { return x*2 + k }) {
			n += x
		}
	}
	fmt.Println(n)
}
