package main

import (
	"fmt"
	"slices"
	"strconv"
)

func main() {
	x := 1
	counts := map[string]int{}
	for i := 0; i < 3000000; i++ {
		x = (x*1103515245 + 12345) % 2147483648
		counts["w"+strconv.Itoa((x/65536)%20000)]++
	}
	words := make([]string, 0, len(counts))
	for w := range counts {
		words = append(words, w)
	}
	slices.Sort(words)
	sum := 0
	for i, w := range words {
		sum = (sum*31 + counts[w]*i) % 1000003
	}
	fmt.Println(len(words), words[100], sum)
}
