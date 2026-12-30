package main

import (
	"fmt"
	"strings"
)

func main() {
	s := strings.Repeat("systems programming!", 500000)
	h := uint64(0xcbf29ce484222325)
	for i := 0; i < len(s); i++ {
		h = (h ^ uint64(s[i])) * 1099511628211
	}
	fmt.Println(int64(h))
}
