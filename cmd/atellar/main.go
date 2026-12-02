// atellar is the single Atellar binary: Hub, Manager, agent, DNS, ingress
// and the CLI. Run `atellar --help` for the command list.
package main

import "github.com/hasirciogluhq/atellar/internal/cli"

func main() { cli.Execute() }
