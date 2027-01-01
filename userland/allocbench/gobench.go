// gobench: what MADV_FREE and MADV_DONTNEED cost a Go program (docs/kernel/memory.md, MADV_FREE).
// The heap grows to 256 MiB and falls to nothing in every round, and the runtime gives the rest back. Run it with
// GODEBUG=madvdontneed=0 (MADV_FREE) and GODEBUG=madvdontneed=1 (MADV_DONTNEED, the default of Go).
// Built by hand, as the image build has no Go: CGO_ENABLED=0 GOARCH=amd64|arm64 go build -o gobench gobench.go
package main

import (
	"fmt"
	"runtime"
	"runtime/debug"
	"runtime/metrics"
	"syscall"
	"time"
)

const (
	rounds = 20
	blocks = 4096
	size   = 64 << 10
)

var live [][]byte

func round(giveBack bool) time.Duration {
	t := time.Now()
	for i := 0; i < blocks; i++ {
		b := make([]byte, size)
		for o := 0; o < size; o += 4096 {
			b[o] = 1
		}
		live = append(live, b)
	}
	live = live[:0]
	clear(live[:cap(live)])
	if giveBack {
		debug.FreeOSMemory()
	} else {
		runtime.GC()
	}
	return time.Since(t)
}

func best(giveBack bool) float64 {
	m := time.Hour
	for i := 0; i < rounds; i++ {
		m = min(m, round(giveBack))
	}
	return float64(m.Nanoseconds()) / blocks
}

func main() {
	// keep: the runtime's own background work only, which gives back little at a time. back: all free memory after every round.
	keep := best(false)
	back := best(true)
	s := []metrics.Sample{{Name: "/cpu/classes/scavenge/total:cpu-seconds"}, {Name: "/cpu/classes/total:cpu-seconds"}}
	metrics.Read(s)
	var u syscall.Rusage
	syscall.Getrusage(syscall.RUSAGE_SELF, &u)
	fmt.Printf("BENCH go_keep=%.0f go_back=%.0f\n", keep, back)
	fmt.Printf("gobench: peak %d KiB, %d faults, giving back took %.3f of %.3f CPU seconds\n", u.Maxrss, u.Minflt, s[0].Value.Float64(), s[1].Value.Float64())
}
