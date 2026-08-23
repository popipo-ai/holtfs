//go:build linux && amd64 && cgo

package holtfs

import (
	"strings"
	"testing"
)

func boundLayoutFixture() DatabaseLayout {
	return DatabaseLayout{
		Mode: LayoutBound,
		FileGraph: &FileGraphBinding{
			Nodes: NodeTableBinding{
				Table: "legacy.files",
				Columns: NodeColumns{
					ID: "id", WorkspaceID: "workspace_id", ParentID: "parent_file_id",
					Name: "basename", Kind: "node_kind", CurrentRevisionID: "current_version_id",
					DeletedAt: "deleted_at", CreatedAt: "created_at", ModifiedAt: "updated_at",
				},
			},
			Revisions: RevisionTableBinding{
				Table: "legacy.file_versions",
				Columns: RevisionColumns{
					ID: "id", NodeID: "file_id", BaseRevisionID: "base_version_id",
					Storage: "storage", ContentText: "content", ContentKey: "object_key",
					ContentHash: "content_hash", SizeBytes: "size", MimeType: "mime",
					Status: "commit_status", Actor: "actor", CreatedAt: "created_at",
				},
			},
			RevisionMetadata: MetadataTableBinding{
				Table: "legacy.file_version_provenance",
				Columns: MetadataColumns{
					RevisionID: "revision_id", IntegrityStatus: "integrity_status",
					ContentOwnership: "content_ownership", CreatedAt: "created_at",
				},
			},
		},
	}
}

func TestLayoutMarshalProducesCoreShape(t *testing.T) {
	encoded, err := boundLayoutFixture().marshal()
	if err != nil {
		t.Fatalf("marshal layout: %v", err)
	}
	for _, needle := range []string{
		`"mode":"bound"`,
		`"contract_version":1`,
		`"table":"legacy.files"`,
		`"name":"basename"`,
		`"parent_id":"parent_file_id"`,
		`"table":"legacy.file_versions"`,
		`"node_id":"file_id"`,
		`"content_text":"content"`,
		`"table":"legacy.file_version_provenance"`,
	} {
		if !strings.Contains(encoded, needle) {
			t.Errorf("marshalled layout missing %s: %s", needle, encoded)
		}
	}
}

func TestLayoutValidateRules(t *testing.T) {
	boundWithoutGraph := DatabaseLayout{Mode: LayoutBound}
	if err := boundWithoutGraph.validate(); err == nil {
		t.Fatal("bound without file_graph must fail validation")
	}
	unknown := DatabaseLayout{Mode: LayoutMode("mystery")}
	if err := unknown.validate(); err == nil {
		t.Fatal("unknown mode must fail validation")
	}
	valid := boundLayoutFixture()
	if err := valid.validate(); err != nil {
		t.Fatalf("valid layout must pass validation: %v", err)
	}
}

func TestBindingConfigCarriesLayoutJSON(t *testing.T) {
	layout := boundLayoutFixture()
	config := Config{
		Database: DatabaseConfig{
			URL:    "postgres://holtfs_runtime:holtfs-runtime@postgres:5432/postgres",
			Layout: &layout,
		},
	}
	ffiConfig, err := config.bindingConfig()
	if err != nil {
		t.Fatalf("bindingConfig: %v", err)
	}
	if ffiConfig.DatabaseLayout == nil {
		t.Fatal("DatabaseLayout must be set on the FFI config")
	}
	if !strings.Contains(*ffiConfig.DatabaseLayout, `"table":"legacy.files"`) {
		t.Errorf("FFI layout JSON missing table mapping: %s", *ffiConfig.DatabaseLayout)
	}
}
