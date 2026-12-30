package main

import "fmt"

type P struct{ x, y int32 }

func main() {
	var l []P
	for i := int32(0); i < 3000000; i++ {
		l = append(l, P{i, 1})
	}
	n := 0
	for _, p := range l {
		n += int(p.x + p.y)
	}
	fmt.Println(n)
}
