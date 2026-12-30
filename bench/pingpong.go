package main

import "fmt"

func echoer(in, to chan int) {
	for n := range in {
		to <- n
	}
}
func main() {
	in, out := make(chan int, 1), make(chan int, 1)
	go echoer(in, out)
	sum := 0
	for i := 0; i < 1000000; i++ {
		in <- 1
		sum += <-out
	}
	fmt.Println(sum)
}
