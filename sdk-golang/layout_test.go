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

// 列完备性必须在 Go 侧就报错并指出缺哪一列，而不是拖到 Rust open 才失败。
func TestLayoutValidateRejectsIncompleteColumns(t *testing.T) {
	cases := []struct {
		name    string
		mutate  func(*DatabaseLayout)
		wantSub string
	}{
		{
			name:    "missing node column",
			mutate:  func(l *DatabaseLayout) { l.FileGraph.Nodes.Columns.Name = "" },
			wantSub: "file_graph.nodes.columns.name",
		},
		{
			name:    "blank revision column",
			mutate:  func(l *DatabaseLayout) { l.FileGraph.Revisions.Columns.ContentText = "   " },
			wantSub: "file_graph.revisions.columns.content_text",
		},
		{
			name:    "missing metadata table",
			mutate:  func(l *DatabaseLayout) { l.FileGraph.RevisionMetadata.Table = "" },
			wantSub: "file_graph.revision_metadata.table",
		},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			layout := boundLayoutFixture()
			testCase.mutate(&layout)
			err := layout.validate()
			if err == nil {
				t.Fatal("incomplete binding must fail validation")
			}
			if !strings.Contains(err.Error(), testCase.wantSub) {
				t.Errorf("error must locate %s, got: %v", testCase.wantSub, err)
			}
		})
	}
}

func TestLayoutContractVersion(t *testing.T) {
	layout := boundLayoutFixture()
	layout.ContractVersion = 1
	if err := layout.validate(); err != nil {
		t.Fatalf("explicit supported version must pass: %v", err)
	}
	encoded, err := layout.marshal()
	if err != nil {
		t.Fatalf("marshal layout: %v", err)
	}
	if !strings.Contains(encoded, `"contract_version":1`) {
		t.Errorf("explicit version must round-trip: %s", encoded)
	}

	layout.ContractVersion = 2
	if err := layout.validate(); err == nil {
		t.Fatal("unsupported contract version must fail validation")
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
