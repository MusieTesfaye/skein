package main

import (
	"fmt"
	"strconv"
	"strings"
)

func main() {
	total := 0
	for k := 0; k < 20; k++ {
		var b strings.Builder
		for i := 0; i < 200000; i++ {
			b.WriteString("item ")
			b.WriteString(strconv.Itoa(i))
			b.WriteString(", ")
		}
		s := b.String()
		parts := strings.Split(s, ", ")
		total += len(s) + len(parts)
		for _, p := range parts {
			if strings.Contains(p, "99") {
				total++
			}
		}
	}
	fmt.Println(total)
}
