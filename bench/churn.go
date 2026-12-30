package main

import "fmt"

func work(n int, to chan int) { to <- n }
func main() {
	sum := 0
	in := make(chan int, 100)
	for i := 0; i < 3000; i++ {
		for j := 0; j < 100; j++ {
			go work(j, in)
		}
		for j := 0; j < 100; j++ {
			sum += <-in
		}
	}
	fmt.Println(sum)
}
