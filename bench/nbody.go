package main

import (
	"fmt"
	"math"
)

type Body struct{ x, y, z, vx, vy, vz, mass float64 }

func advance(b []Body, dt float64) {
	for i := range b {
		p := &b[i]
		for j := i + 1; j < len(b); j++ {
			q := &b[j]
			dx, dy, dz := p.x-q.x, p.y-q.y, p.z-q.z
			d2 := dx*dx + dy*dy + dz*dz
			mag := dt / (d2 * math.Sqrt(d2))
			mi, mj := p.mass, q.mass
			p.vx -= dx * mj * mag
			p.vy -= dy * mj * mag
			p.vz -= dz * mj * mag
			q.vx += dx * mi * mag
			q.vy += dy * mi * mag
			q.vz += dz * mi * mag
		}
	}
	for i := range b {
		p := &b[i]
		p.x += dt * p.vx
		p.y += dt * p.vy
		p.z += dt * p.vz
	}
}
func energy(b []Body) float64 {
	e := 0.0
	for i, p := range b {
		e += 0.5 * p.mass * (p.vx*p.vx + p.vy*p.vy + p.vz*p.vz)
		for _, q := range b[i+1:] {
			dx, dy, dz := p.x-q.x, p.y-q.y, p.z-q.z
			e -= p.mass * q.mass / math.Sqrt(dx*dx+dy*dy+dz*dz)
		}
	}
	return e
}
func main() {
	var b []Body
	for i := 0; i < 5; i++ {
		f, m := float64(i), 0.04
		if i == 0 {
			m = 39.5
		}
		b = append(b, Body{f * 5.0, f*3.0 + 1.0, f * 0.5, 0.1 * f, 0.5 - 0.1*f, 0.01 * f, m})
	}
	fmt.Printf("%.6f\n", energy(b))
	for i := 0; i < 2000000; i++ {
		advance(b, 0.001)
	}
	fmt.Printf("%.6f\n", energy(b))
}
