//go:build linux && amd64 && cgo

package holtfs

import (
	"encoding/json"
	"strings"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

// CommandCatalog is the static, versioned Rust L2 command discovery contract.
type CommandCatalog struct {
	SchemaVersion         uint16        `json:"schema_version"`
	SurfaceID             string        `json:"surface_id"`
	SurfaceVersion        string        `json:"surface_version"`
	ImplementationVersion string        `json:"implementation_version"`
	Fingerprint           string        `json:"fingerprint"`
	Grammar               ShellGrammar  `json:"grammar"`
	Commands              []CommandSpec `json:"commands"`
}

// ShellGrammar is the static whitelist understood by the restricted Rust parser.
type ShellGrammar struct {
	Quoting              []string          `json:"quoting"`
	Composition          []string          `json:"composition"`
	Redirections         []RedirectionSpec `json:"redirections"`
	OptionTerminator     string            `json:"option_terminator"`
	UnsupportedErrorCode string            `json:"unsupported_error_code"`
	Limits               []string          `json:"limits"`
}

// RedirectionSpec describes one supported output redirect.
type RedirectionSpec struct {
	Operator string   `json:"operator"`
	Commands []string `json:"commands"`
	Effect   string   `json:"effect"`
}

// CommandSpec describes one registered handler without implying runtime availability.
type CommandSpec struct {
	Name                string           `json:"name"`
	Usage               string           `json:"usage"`
	Summary             string           `json:"summary"`
	Category            string           `json:"category"`
	Stdin               string           `json:"stdin"`
	Stdout              string           `json:"stdout"`
	Mutation            MutationSpec     `json:"mutation"`
	Options             []CommandOption  `json:"options"`
	Statuses            []ExitStatusSpec `json:"statuses"`
	RuntimeRequirements []string         `json:"runtime_requirements"`
	Examples            []CommandExample `json:"examples"`
}

// MutationSpec states whether a command writes and which forms are conditional writes.
type MutationSpec struct {
	Behavior string   `json:"behavior"`
	Forms    []string `json:"forms"`
}

// CommandOption is one accepted flag spelling and optional following value.
type CommandOption struct {
	Forms       []string `json:"forms"`
	ValueName   *string  `json:"value_name"`
	Description string   `json:"description"`
}

// ExitStatusSpec explains a non-error process status.
type ExitStatusSpec struct {
	Status  uint8  `json:"status"`
	Meaning string `json:"meaning"`
}

// CommandExample is parser-checked shell source with a concise description.
type CommandExample struct {
	Source      string `json:"source"`
	Description string `json:"description"`
}

// BuiltinCommandCatalog returns the Rust L2 command contract without opening a workspace.
func BuiltinCommandCatalog() (CommandCatalog, error) {
	outcome, panicErr := safeCall(bindings.BuiltinCommandCatalogJson)
	if panicErr != nil {
		return CommandCatalog{}, panicErr
	}
	if err := bindingError(outcome.Error); err != nil {
		return CommandCatalog{}, err
	}
	var catalog CommandCatalog
	if err := json.Unmarshal([]byte(outcome.Value), &catalog); err != nil {
		return CommandCatalog{}, internalError("decode native command catalog")
	}
	if catalog.SchemaVersion == 0 || catalog.SurfaceID != "holtfs.shell.rust-l2" ||
		!strings.HasPrefix(catalog.Fingerprint, "sha256:") || len(catalog.Commands) == 0 {
		return CommandCatalog{}, internalError("native command catalog failed boundary validation")
	}
	return catalog, nil
}
