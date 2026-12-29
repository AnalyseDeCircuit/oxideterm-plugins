package main

import (
	"os"

	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sdk"
	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver/mysql"
	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/workbench"
)

func main() {
	if sdk.Run(os.Stdin, sdk.NewHost(os.Stdout, "com.oxideterm.mysql"), workbench.Factory(mysql.Connect)) != nil {
		os.Exit(1)
	}
}
