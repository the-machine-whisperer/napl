package main

import (
	"encoding/csv"
	"fmt"
	"io"
	"strconv"
	"strings"
)

type DataError struct {
	Row     int
	Message string
}

func (e *DataError) Error() string {
	return fmt.Sprintf("row %d: %s", e.Row, e.Message)
}

func resolveColumn(header []string, spec string) (int, error) {
	if number, err := strconv.Atoi(spec); err == nil {
		if number < 1 || number > len(header) {
			return 0, fmt.Errorf("column %d out of range 1..%d", number, len(header))
		}
		return number - 1, nil
	}
	for index, name := range header {
		if strings.TrimSpace(name) == spec {
			return index, nil
		}
	}
	return 0, fmt.Errorf("no column named %q", spec)
}

func ReadColumn(input io.Reader, spec string, separator rune) ([]float64, error) {
	reader := csv.NewReader(input)
	reader.Comma = separator
	reader.FieldsPerRecord = -1
	header, err := reader.Read()
	if err != nil {
		return nil, fmt.Errorf("reading header: %w", err)
	}
	index, err := resolveColumn(header, spec)
	if err != nil {
		return nil, err
	}
	values := []float64{}
	row := 1
	for {
		record, err := reader.Read()
		if err == io.EOF {
			return values, nil
		}
		row++
		if err != nil {
			return nil, &DataError{Row: row, Message: err.Error()}
		}
		if index >= len(record) {
			continue
		}
		cell := strings.TrimSpace(record[index])
		if cell == "" {
			continue
		}
		value, err := strconv.ParseFloat(cell, 64)
		if err != nil {
			return nil, &DataError{Row: row, Message: fmt.Sprintf("%q is not a number", cell)}
		}
		values = append(values, value)
	}
}
