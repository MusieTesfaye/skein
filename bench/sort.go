package main

import (
	"fmt"
	"slices"
)

func main() {
	x := 1
	var a []int
	for i := 0; i < 2000000; i++ {
		x = (x*1103515245 + 12345) % 2147483648
		a = append(a, x)
	}
	slices.Sort(a)
	sum := 0
	for i, v := range a {
		sum = (sum*31 + v*(i%7)) % 1000003
	}
	fmt.Println(sum)
}
