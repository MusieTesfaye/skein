// Finds the primes below 3,000,000 by division, on all processors.
package main

import (
	"fmt"
	"runtime"
	"sync"
	"sync/atomic"
)

func isPrime(n int64) bool {
	if n < 2 {
		return false
	}
	for i := int64(2); i*i <= n; i++ {
		if n%i == 0 {
			return false
		}
	}
	return true
}
func main() {
	const n, step = 3000000, 46875
	found := make([]bool, n)
	var next atomic.Int64
	var wg sync.WaitGroup
	for w := 0; w < runtime.NumCPU(); w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				from := next.Add(step) - step
				if from >= n {
					return
				}
				for i := from; i < min(from+step, n); i++ {
					found[i] = isPrime(i)
				}
			}
		}()
	}
	wg.Wait()
	count := 0
	for _, yes := range found {
		if yes {
			count++
		}
	}
	fmt.Println(count)
}
