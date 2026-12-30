package main

import (
	"fmt"
	"slices"
	"strconv"
	"strings"
)

type P struct {
	id   int
	name string
	v    float64
}

func main() {
	l := []P{}
	for i := 0; i < 1000000; i++ {
		l = append(l, P{i, "name" + strconv.Itoa(i%1000), float64(i) * 0.5})
	}
	s := 0.0
	for k := 0; k < 5; k++ {
		q := make([]*P, len(l))
		for i := range l {
			q[i] = &l[i]
		}
		slices.SortStableFunc(q, func(a, b *P) int { return strings.Compare(a.name, b.name) })
		s += q[0].v + float64(q[1].id*0)
		for i := range l {
			l[i].v += 1.0
		}
	}
	fmt.Println(s)
}
