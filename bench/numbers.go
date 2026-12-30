package main

import "fmt"

func main() {
	m := map[int]int{}
	x := 1
	for i := 0; i < 5000000; i++ {
		x = (x*1103515245 + 12345) & 2147483647
		m[x%200000]++
	}
	n := 0
	for k, v := range m {
		n ^= k * v
	}
	fmt.Println(len(m), n)
}
