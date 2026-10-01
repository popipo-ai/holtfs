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

// currentOnlyLayoutFixture 是 legacy_co.files 单表（schema/0005 §2 的 17 列形状）。
func currentOnlyLayoutFixture() DatabaseLayout {
	return DatabaseLayout{
		Mode:            LayoutBound,
		ContractVersion: 2,
		RevisionChain:   RevisionCurrentOnly,
		CurrentOnlyGraph: &CurrentOnlyFileGraphBinding{
			Nodes: CurrentOnlyNodeTableBinding{
				Table: "legacy_co.files",
				Columns: CurrentOnlyNodeColumns{
					ID: "id", WorkspaceID: "workspace_id", ParentID: "parent_file_id",
					Name: "basename", Kind: "node_kind", CurrentRevisionID: "current_version_id",
					DeletedAt: "deleted_at", CreatedAt: "created_at", ModifiedAt: "updated_at",
					ContentText: "content", ContentKey: "object_key", ContentHash: "content_hash",
					SizeBytes: "size", MimeType: "mime", Actor: "actor",
					IntegrityStatus: "integrity_status", ContentOwnership: "content_ownership",
				},
			},
		},
	}
}

// schema/0005 §1：current_only 必须显式 version 2、单表绑定、与 full 图互斥；
// full 的渲染字节不含 revision_chain 键（既有部署的 fingerprint 语义不变）。
func TestCurrentOnlyLayoutMarshalAndValidate(t *testing.T) {
	layout := currentOnlyLayoutFixture()
	if err := layout.validate(); err != nil {
		t.Fatalf("valid current_only layout must pass validation: %v", err)
	}
	encoded, err := layout.marshal()
	if err != nil {
		t.Fatalf("marshal current_only layout: %v", err)
	}
	for _, needle := range []string{
		`"mode":"bound"`,
		`"contract_version":2`,
		`"revision_chain":"current_only"`,
		`"table":"legacy_co.files"`,
		`"content_text":"content"`,
		`"integrity_status":"integrity_status"`,
	} {
		if !strings.Contains(encoded, needle) {
			t.Errorf("marshalled current_only layout missing %s: %s", needle, encoded)
		}
	}
	for _, absent := range []string{`"revisions"`, `"revision_metadata"`} {
		if strings.Contains(encoded, absent) {
			t.Errorf("current_only layout must not carry %s: %s", absent, encoded)
		}
	}

	// full 的渲染不带 revision_chain 键（D-impl-11）。
	full, err := boundLayoutFixture().marshal()
	if err != nil {
		t.Fatalf("marshal full layout: %v", err)
	}
	if strings.Contains(full, "revision_chain") {
		t.Errorf("full layout must not carry the revision_chain key: %s", full)
	}
}

func TestCurrentOnlyLayoutValidationRules(t *testing.T) {
	cases := []struct {
		name    string
		mutate  func(*DatabaseLayout)
		wantSub string
	}{
		{
			name: "implicit version 1",
			mutate: func(l *DatabaseLayout) {
				l.ContractVersion = 0
			},
			wantSub: "contract_version",
		},
		{
			name: "full closure under current_only",
			mutate: func(l *DatabaseLayout) {
				l.FileGraph = boundLayoutFixture().FileGraph
			},
			wantSub: "mutually exclusive",
		},
		{
			name: "current_only graph under full",
			mutate: func(l *DatabaseLayout) {
				l.RevisionChain = RevisionFull
				l.ContractVersion = 1
			},
			wantSub: "revision_chain current_only",
		},
		{
			name: "managed current_only",
			mutate: func(l *DatabaseLayout) {
				l.Mode = LayoutManaged
			},
			wantSub: "managed layout",
		},
		{
			name: "missing content column",
			mutate: func(l *DatabaseLayout) {
				l.CurrentOnlyGraph.Nodes.Columns.ContentHash = ""
			},
			wantSub: "file_graph.nodes.columns.content_hash",
		},
	}
	for _, testCase := range cases {
		t.Run(testCase.name, func(t *testing.T) {
			layout := currentOnlyLayoutFixture()
			testCase.mutate(&layout)
			err := layout.validate()
			if err == nil {
				t.Fatal("invalid current_only layout must fail validation")
			}
			if !strings.Contains(err.Error(), testCase.wantSub) {
				t.Errorf("error must locate %s, got: %v", testCase.wantSub, err)
			}
		})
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
