// Makes trees of 65,535 nodes and counts them, 200 times. The leaves need no memory, as in the other programs.
package main

import "fmt"

type T struct{ l, r *T }

func mk(d int) *T {
	if d == 0 {
		return nil
	}
	return &T{mk(d - 1), mk(d - 1)}
}
func check(t *T) int {
	if t == nil {
		return 1
	}
	return check(t.l) + check(t.r) + 1
}
func main() {
	n := 0
	for i := 0; i < 200; i++ {
		n += check(mk(15))
	}
	fmt.Println(n)
}
