package main

import "fmt"

func main() {
	var b []byte
	for i := 0; i < 20000000; i++ {
		b = append(b, byte(i))
	}
	for k := 0; k < 5; k++ {
		for i := range b {
			b[i] ^= 90
		}
	}
	fmt.Println(b[7])
}
