# go-cli-csvstat

`csvstat` prints summary statistics for one numeric column of a CSV file.

    csvstat -col price data.csv
    cat data.csv | csvstat -col 2 -sep ';'

`-col` takes a header name or a 1-based column number. The output is one line per statistic: `count`, `min`, `max`,
`mean`. Rows whose cell is empty are skipped; a non-numeric cell is an error that names the row. Exit status is 0 on
success, 1 on a data error, 2 on a usage error. Run `go test ./...` for the tests.
