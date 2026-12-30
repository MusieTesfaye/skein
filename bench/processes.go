package main

import (
	"fmt"
	"time"
)

func relay(in, next chan int) { next <- (<-in) + 1 }
func main() {
	start := time.Now()
	first := make(chan int, 1)
	next := first
	for i := 0; i < 100000; i++ {
		in := make(chan int, 1)
		go relay(in, next)
		next = in
	}
	mid := time.Now()
	next <- 0
	n := <-first
	fmt.Println(n, "hops, spawn", mid.Sub(start).Milliseconds(), "ms, ring", time.Since(mid).Milliseconds(), "ms")
}
