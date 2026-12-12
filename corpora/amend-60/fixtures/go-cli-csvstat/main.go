package main

import (
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"unicode/utf8"
)

func run(args []string, stdin io.Reader, stdout io.Writer, stderr io.Writer) int {
	flags := flag.NewFlagSet("csvstat", flag.ContinueOnError)
	flags.SetOutput(stderr)
	column := flags.String("col", "", "column name or 1-based number")
	separator := flags.String("sep", ",", "field separator")
	if err := flags.Parse(args); err != nil {
		return 2
	}
	if *column == "" || utf8.RuneCountInString(*separator) != 1 || flags.NArg() > 1 {
		fmt.Fprintln(stderr, "usage: csvstat -col <name|n> [-sep <char>] [file]")
		return 2
	}
	input := stdin
	if flags.NArg() == 1 {
		file, err := os.Open(flags.Arg(0))
		if err != nil {
			fmt.Fprintln(stderr, err)
			return 1
		}
		defer file.Close()
		input = file
	}
	sep, _ := utf8.DecodeRuneInString(*separator)
	values, err := ReadColumn(input, *column, sep)
	if err != nil {
		fmt.Fprintln(stderr, err)
		return 1
	}
	summary, err := Summarize(values)
	if errors.Is(err, ErrNoValues) {
		fmt.Fprintln(stderr, "no numeric values in column", *column)
		return 1
	}
	for _, line := range summary.Lines() {
		fmt.Fprintln(stdout, line)
	}
	return 0
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdin, os.Stdout, os.Stderr))
}
