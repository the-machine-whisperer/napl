package main

import (
	"bytes"
	"strings"
	"testing"
)

func runWith(input string, args ...string) (int, string, string) {
	var stdout, stderr bytes.Buffer
	code := run(args, strings.NewReader(input), &stdout, &stderr)
	return code, stdout.String(), stderr.String()
}

const sample = "item,price,qty\nbolt,0.50,10\nnut,0.25,\nwasher,1.25,4\n"

func TestByName(t *testing.T) {
	code, out, _ := runWith(sample, "-col", "price")
	if code != 0 || out != "count 3\nmin 0.25\nmax 1.25\nmean 0.67\n" {
		t.Fatalf("code %d out %q", code, out)
	}
}

func TestByNumberSkipsEmptyCells(t *testing.T) {
	code, out, _ := runWith(sample, "-col", "3")
	if code != 0 || !strings.HasPrefix(out, "count 2\n") {
		t.Fatalf("code %d out %q", code, out)
	}
}

func TestSeparator(t *testing.T) {
	code, out, _ := runWith("a;b\n1;2\n3;4\n", "-col", "b", "-sep", ";")
	if code != 0 || !strings.Contains(out, "mean 3.00") {
		t.Fatalf("code %d out %q", code, out)
	}
}

func TestNonNumericCellNamesTheRow(t *testing.T) {
	code, _, errOut := runWith("a\n1\nx\n", "-col", "a")
	if code != 1 || !strings.Contains(errOut, "row 3") {
		t.Fatalf("code %d err %q", code, errOut)
	}
}

func TestUsageErrors(t *testing.T) {
	if code, _, _ := runWith(sample); code != 2 {
		t.Fatalf("missing -col: code %d", code)
	}
	if code, _, _ := runWith(sample, "-col", "price", "-sep", ";;"); code != 2 {
		t.Fatalf("bad -sep: code %d", code)
	}
	if code, _, errOut := runWith(sample, "-col", "weight"); code != 1 || !strings.Contains(errOut, "weight") {
		t.Fatalf("unknown column: code %d", code)
	}
}
