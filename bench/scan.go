package main

import (
	"fmt"
	"strings"
)

func main() {
	s := strings.Repeat("The quick brown fox, jumps over 13 lazy dogs. ", 200000)
	w, inw, d, u := 0, false, 0, 0
	for k := 0; k < 5; k++ {
		for i := 0; i < len(s); i++ {
			c := s[i]
			if c >= '0' && c <= '9' {
				d++
			}
			if c >= 'A' && c <= 'Z' {
				u++
			}
			if c == ' ' || c == '.' || c == ',' {
				inw = false
			} else if !inw {
				inw = true
				w++
			}
		}
	}
	fmt.Println(w, d, u)
}
