package mysql

import (
	_ "embed"
	"encoding/json"
)

//go:embed locales.json
var Translations json.RawMessage
