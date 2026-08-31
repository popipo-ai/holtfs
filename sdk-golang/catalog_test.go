//go:build linux && amd64 && cgo

package holtfs

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestBuiltinCommandCatalogDoesNotRequireAClient(t *testing.T) {
	catalog, err := BuiltinCommandCatalog()
	if err != nil {
		t.Fatalf("command catalog: %v", err)
	}
	if catalog.SchemaVersion != 1 || catalog.SurfaceID != "holtfs.shell.rust-l2" {
		t.Fatalf("unexpected command surface: %q", catalog.SurfaceID)
	}
	if len(catalog.Commands) != 19 {
		t.Fatalf("command count = %d, want 19", len(catalog.Commands))
	}
	foundHelp := false
	for _, command := range catalog.Commands {
		if command.Name == "help" {
			foundHelp = command.Usage == "help [--json] [command]"
		}
	}
	if !foundHelp {
		t.Fatal("catalog does not contain the registered help command")
	}
	var encoded bytes.Buffer
	encoder := json.NewEncoder(&encoded)
	encoder.SetEscapeHTML(false)
	err = encoder.Encode(catalog)
	if err != nil {
		t.Fatalf("encode command catalog: %v", err)
	}
	fixture, err := readCommandCatalogFixture()
	if err != nil {
		t.Fatalf("read command catalog fixture: %v", err)
	}
	if !bytes.Equal(bytes.TrimSpace(encoded.Bytes()), bytes.TrimSpace(fixture)) {
		t.Fatal("Go command catalog differs from the canonical Rust fixture")
	}
}

func readCommandCatalogFixture() ([]byte, error) {
	for _, candidate := range []string{
		"../sdk-contract/command-catalog-v1.json",
		"sdk-contract/command-catalog-v1.json",
	} {
		fixture, err := os.ReadFile(filepath.Clean(candidate))
		if err == nil {
			return fixture, nil
		}
		if !os.IsNotExist(err) {
			return nil, err
		}
	}
	return nil, os.ErrNotExist
}
