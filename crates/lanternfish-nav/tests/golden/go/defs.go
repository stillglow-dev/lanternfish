// Package golden: every Go definition form.
package golden

import enc "encoding/json"

/* block comment */
var Global = 1

var (
	a, b int
)

const Max = 8

const (
	X = iota
	Y
)

type Config struct {
	Name string `json:"name"`
	port int
}

type Store interface {
	Get() int
}

type Alias = Config

func ParseConfig() *Config {
	s := "interpreted string"
	r := `raw string`
	c := 'x'
	_, _, _ = s, r, c
	return nil
}

func (c *Config) Method() {}
