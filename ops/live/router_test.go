package main

import (
	"testing"
	"time"
)

func TestJoinAfterCut(t *testing.T) {
	var g group
	first, leave := g.join()
	g.finish(time.Now())
	if first.Err() == nil {
		t.Fatal("straggler survived the cut")
	}
	second, done := g.join()
	defer done()
	leave()
	if second.Err() != nil {
		t.Fatal("straggler cancelled a new request")
	}
	g.finish(time.Now())
	if second.Err() == nil {
		t.Fatal("retry failed to drain its own requests")
	}
}
