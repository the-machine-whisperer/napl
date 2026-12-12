package main

import (
	"errors"
	"reflect"
	"testing"
)

func TestSummarize(t *testing.T) {
	summary, err := Summarize([]float64{4, 1, 7})
	if err != nil {
		t.Fatal(err)
	}
	want := Summary{Count: 3, Min: 1, Max: 7, Mean: 4}
	if summary != want {
		t.Fatalf("got %+v want %+v", summary, want)
	}
	lines := []string{"count 3", "min 1.00", "max 7.00", "mean 4.00"}
	if !reflect.DeepEqual(summary.Lines(), lines) {
		t.Fatalf("got %v", summary.Lines())
	}
}

func TestSummarizeEmpty(t *testing.T) {
	if _, err := Summarize(nil); !errors.Is(err, ErrNoValues) {
		t.Fatalf("got %v", err)
	}
}
