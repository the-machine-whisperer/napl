package main

import (
	"errors"
	"fmt"
	"math"
)

type Summary struct {
	Count int
	Min   float64
	Max   float64
	Mean  float64
}

var ErrNoValues = errors.New("no numeric values")

func Summarize(values []float64) (Summary, error) {
	if len(values) == 0 {
		return Summary{}, ErrNoValues
	}
	summary := Summary{Count: len(values), Min: math.Inf(1), Max: math.Inf(-1)}
	total := 0.0
	for _, value := range values {
		summary.Min = math.Min(summary.Min, value)
		summary.Max = math.Max(summary.Max, value)
		total += value
	}
	summary.Mean = total / float64(len(values))
	return summary, nil
}

func (s Summary) Lines() []string {
	return []string{
		fmt.Sprintf("count %d", s.Count),
		fmt.Sprintf("min %s", formatNumber(s.Min)),
		fmt.Sprintf("max %s", formatNumber(s.Max)),
		fmt.Sprintf("mean %s", formatNumber(s.Mean)),
	}
}

func formatNumber(value float64) string {
	return fmt.Sprintf("%.2f", value)
}
