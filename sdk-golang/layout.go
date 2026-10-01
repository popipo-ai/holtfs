//go:build linux && amd64 && cgo

package holtfs

import (
	"encoding/json"
	"fmt"
	"maps"
	"slices"
	"strings"
)

// layoutContractVersion is the layout contract version this SDK encodes for the
// default full profile; it is versioned independently of the schema contract
// (specs/schema/0004 §2).
const layoutContractVersion = 1

// currentOnlyLayoutContractVersion is the layout contract version that the
// current_only profile must declare explicitly (specs/schema/0005 §1).
const currentOnlyLayoutContractVersion = 2

// LayoutMode selects the DbLayout mode (spec 0014).
type LayoutMode string

const (
	// LayoutManaged uses HoltFS-owned canonical tables (default behavior).
	LayoutManaged LayoutMode = "managed"
	// LayoutBound binds the logical contract to existing contract-compatible
	// PostgreSQL tables owned by the host (identifier-only mapping).
	LayoutBound LayoutMode = "bound"
)

// DatabaseLayout declares the logical-contract to physical-identifier binding
// for one database. The zero value (nil pointer on DatabaseConfig.Layout) keeps
// the canonical managed layout.
type DatabaseLayout struct {
	Mode LayoutMode
	// ContractVersion pins the layout contract version; zero means the version
	// this SDK was built against (layoutContractVersion). current_only must
	// declare 2 explicitly.
	ContractVersion int
	// RevisionChain selects the capability profile (spec 0019); zero is full.
	RevisionChain RevisionChain
	// FileGraph is the full-profile three-table closure (ADR-0011).
	FileGraph *FileGraphBinding
	// CurrentOnlyGraph is the current_only single-table binding (schema/0005 §2).
	// Mutually exclusive with FileGraph; required when RevisionChain is
	// current_only, forbidden otherwise.
	CurrentOnlyGraph *CurrentOnlyFileGraphBinding
}

// FileGraphBinding is the relational closure nodes + revisions +
// revision_metadata: all three tables must be bound together (ADR-0011).
type FileGraphBinding struct {
	Nodes            NodeTableBinding
	Revisions        RevisionTableBinding
	RevisionMetadata MetadataTableBinding
}

// CurrentOnlyFileGraphBinding is the current_only profile's file_graph: only the
// nodes table, carrying the content columns (schema/0005 §2).
type CurrentOnlyFileGraphBinding struct {
	Nodes CurrentOnlyNodeTableBinding
}

// NodeTableBinding binds the logical nodes table.
type NodeTableBinding struct {
	Table   string
	Columns NodeColumns
}

// NodeColumns maps logical node fields to physical column names.
type NodeColumns struct {
	ID                string
	WorkspaceID       string
	ParentID          string
	Name              string
	Kind              string
	CurrentRevisionID string
	DeletedAt         string
	CreatedAt         string
	ModifiedAt        string
}

// CurrentOnlyNodeTableBinding binds the current_only nodes table.
type CurrentOnlyNodeTableBinding struct {
	Table   string
	Columns CurrentOnlyNodeColumns
}

// CurrentOnlyNodeColumns maps the current_only node fields (9 tree columns plus
// the 8 content columns carried on the node row, schema/0005 §2).
type CurrentOnlyNodeColumns struct {
	ID                string
	WorkspaceID       string
	ParentID          string
	Name              string
	Kind              string
	CurrentRevisionID string
	DeletedAt         string
	CreatedAt         string
	ModifiedAt        string
	ContentText       string
	ContentKey        string
	ContentHash       string
	SizeBytes         string
	MimeType          string
	Actor             string
	IntegrityStatus   string
	ContentOwnership  string
}

// RevisionTableBinding binds the logical revisions table.
type RevisionTableBinding struct {
	Table   string
	Columns RevisionColumns
}

// RevisionColumns maps logical revision fields to physical column names.
type RevisionColumns struct {
	ID             string
	NodeID         string
	BaseRevisionID string
	Storage        string
	ContentText    string
	ContentKey     string
	ContentHash    string
	SizeBytes      string
	MimeType       string
	Status         string
	Actor          string
	CreatedAt      string
}

// MetadataTableBinding binds the logical revision_metadata table.
type MetadataTableBinding struct {
	Table   string
	Columns MetadataColumns
}

// MetadataColumns maps logical revision_metadata fields to physical column names.
type MetadataColumns struct {
	RevisionID       string
	IntegrityStatus  string
	ContentOwnership string
	CreatedAt        string
}

type layoutDocument struct {
	Mode            LayoutMode         `json:"mode"`
	ContractVersion int                `json:"contract_version"`
	RevisionChain   string             `json:"revision_chain,omitempty"`
	FileGraph       *fileGraphDocument `json:"file_graph,omitempty"`
}

type fileGraphDocument struct {
	Nodes            tableDocument  `json:"nodes"`
	Revisions        *tableDocument `json:"revisions,omitempty"`
	RevisionMetadata *tableDocument `json:"revision_metadata,omitempty"`
}

type tableDocument struct {
	Table   string            `json:"table"`
	Columns map[string]string `json:"columns"`
}

// labeledTable pairs a rendered binding with its logical table name so that
// validation failures can point at the offending table.
type labeledTable struct {
	label string
	doc   tableDocument
}

// document renders the serde shape consumed by holtfs-core. validate walks the
// same rendering, so the logical column set cannot drift between the two.
func (graph FileGraphBinding) document() fileGraphDocument {
	revisions := tableDocument{
		Table: graph.Revisions.Table,
		Columns: map[string]string{
			"id":               graph.Revisions.Columns.ID,
			"node_id":          graph.Revisions.Columns.NodeID,
			"base_revision_id": graph.Revisions.Columns.BaseRevisionID,
			"storage":          graph.Revisions.Columns.Storage,
			"content_text":     graph.Revisions.Columns.ContentText,
			"content_key":      graph.Revisions.Columns.ContentKey,
			"content_hash":     graph.Revisions.Columns.ContentHash,
			"size_bytes":       graph.Revisions.Columns.SizeBytes,
			"mime_type":        graph.Revisions.Columns.MimeType,
			"status":           graph.Revisions.Columns.Status,
			"actor":            graph.Revisions.Columns.Actor,
			"created_at":       graph.Revisions.Columns.CreatedAt,
		},
	}
	metadata := tableDocument{
		Table: graph.RevisionMetadata.Table,
		Columns: map[string]string{
			"revision_id":       graph.RevisionMetadata.Columns.RevisionID,
			"integrity_status":  graph.RevisionMetadata.Columns.IntegrityStatus,
			"content_ownership": graph.RevisionMetadata.Columns.ContentOwnership,
			"created_at":        graph.RevisionMetadata.Columns.CreatedAt,
		},
	}
	return fileGraphDocument{
		Nodes:            fullNodesDocument(graph.Nodes),
		Revisions:        &revisions,
		RevisionMetadata: &metadata,
	}
}

func fullNodesDocument(nodes NodeTableBinding) tableDocument {
	return tableDocument{
		Table: nodes.Table,
		Columns: map[string]string{
			"id":                  nodes.Columns.ID,
			"workspace_id":        nodes.Columns.WorkspaceID,
			"parent_id":           nodes.Columns.ParentID,
			"name":                nodes.Columns.Name,
			"kind":                nodes.Columns.Kind,
			"current_revision_id": nodes.Columns.CurrentRevisionID,
			"deleted_at":          nodes.Columns.DeletedAt,
			"created_at":          nodes.Columns.CreatedAt,
			"modified_at":         nodes.Columns.ModifiedAt,
		},
	}
}

// document renders the current_only single-table shape: only `nodes`, carrying the
// 9 tree columns plus the 8 content columns (schema/0005 §2).
func (graph CurrentOnlyFileGraphBinding) document() fileGraphDocument {
	columns := graph.Nodes.Columns
	return fileGraphDocument{
		Nodes: tableDocument{
			Table: graph.Nodes.Table,
			Columns: map[string]string{
				"id":                  columns.ID,
				"workspace_id":        columns.WorkspaceID,
				"parent_id":           columns.ParentID,
				"name":                columns.Name,
				"kind":                columns.Kind,
				"current_revision_id": columns.CurrentRevisionID,
				"deleted_at":          columns.DeletedAt,
				"created_at":          columns.CreatedAt,
				"modified_at":         columns.ModifiedAt,
				"content_text":        columns.ContentText,
				"content_key":         columns.ContentKey,
				"content_hash":        columns.ContentHash,
				"size_bytes":          columns.SizeBytes,
				"mime_type":           columns.MimeType,
				"actor":               columns.Actor,
				"integrity_status":    columns.IntegrityStatus,
				"content_ownership":   columns.ContentOwnership,
			},
		},
	}
}

// labeled is the validation view of a rendered graph, keyed by field rather
// than by position.
func (doc fileGraphDocument) labeled() []labeledTable {
	labeled := []labeledTable{{label: "nodes", doc: doc.Nodes}}
	if doc.Revisions != nil {
		labeled = append(labeled, labeledTable{label: "revisions", doc: *doc.Revisions})
	}
	if doc.RevisionMetadata != nil {
		labeled = append(labeled, labeledTable{label: "revision_metadata", doc: *doc.RevisionMetadata})
	}
	return labeled
}

// marshal renders the layout document in the exact serde shape consumed by
// holtfs-core (single source of truth for validation; the Rust side revalidates
// everything at open). full keeps the version-1 byte shape without a
// revision_chain key; current_only adds revision_chain and contract version 2.
func (layout DatabaseLayout) marshal() (string, error) {
	document := layoutDocument{
		Mode:            layout.resolvedMode(),
		ContractVersion: layout.resolvedContractVersion(),
	}
	if !layout.resolvedRevisionChain().isFull() {
		document.RevisionChain = layout.resolvedRevisionChain().asString()
	}
	switch layout.resolvedRevisionChain() {
	case RevisionCurrentOnly:
		if layout.CurrentOnlyGraph != nil {
			graph := layout.CurrentOnlyGraph.document()
			document.FileGraph = &graph
		}
	default:
		if layout.FileGraph != nil {
			graph := layout.FileGraph.document()
			document.FileGraph = &graph
		}
	}
	encoded, err := json.Marshal(document)
	if err != nil {
		return "", err
	}
	return string(encoded), nil
}

func (layout DatabaseLayout) resolvedMode() LayoutMode {
	if layout.Mode == "" {
		return LayoutManaged
	}
	return layout.Mode
}

func (layout DatabaseLayout) resolvedContractVersion() int {
	if layout.ContractVersion == 0 {
		return layoutContractVersion
	}
	return layout.ContractVersion
}

func (layout DatabaseLayout) resolvedRevisionChain() RevisionChain {
	if layout.RevisionChain == "" {
		return RevisionFull
	}
	return layout.RevisionChain
}

func (chain RevisionChain) isFull() bool {
	return chain == RevisionFull
}

func (chain RevisionChain) asString() string {
	return string(chain)
}

// validate performs the Go-side completeness checks before crossing the FFI;
// the Rust core revalidates everything at open (identifier grammar, reserved
// words, closure completeness, profile/version combinations).
//
// Column completeness is checked here rather than left to the Rust side so an
// incomplete binding fails where the caller can see which field is missing,
// matching the Node and Python encoders. Labels use the serde key (the wire
// name shared by all three SDKs and specs/schema/0004).
//
// 档位组合规则（schema/0005 §1）：full 恒 version 1；current_only 必须显式
// version 2 且只绑 nodes 单表；两档的图字段互斥。
func (layout DatabaseLayout) validate() error {
	if layout.Mode != "" && layout.Mode != LayoutManaged && layout.Mode != LayoutBound {
		return configError("layout mode must be managed or bound", "database_layout")
	}
	mode := layout.resolvedMode()
	chain := layout.resolvedRevisionChain()
	if chain != RevisionFull && chain != RevisionCurrentOnly {
		return configError("layout revision_chain must be full or current_only", "database_layout")
	}
	if layout.FileGraph != nil && layout.CurrentOnlyGraph != nil {
		return configError(
			"file_graph binding shapes are mutually exclusive per revision_chain profile",
			"database_layout",
		)
	}
	if mode == LayoutManaged && (layout.FileGraph != nil || layout.CurrentOnlyGraph != nil) {
		return configError(
			"managed layout must not declare file_graph bindings",
			"database_layout",
		)
	}
	if chain == RevisionCurrentOnly {
		if mode != LayoutBound {
			return configError(
				"revision_chain current_only is only valid with mode bound",
				"database_layout",
			)
		}
		if layout.resolvedContractVersion() != currentOnlyLayoutContractVersion {
			return configError(
				"revision_chain current_only requires an explicit contract_version 2",
				"database_layout",
			)
		}
		if layout.FileGraph != nil {
			return configError(
				"revision_chain current_only binds only the nodes table (with content columns)",
				"database_layout",
			)
		}
		if layout.CurrentOnlyGraph == nil {
			return configError(
				"revision_chain current_only requires a nodes binding with content columns",
				"database_layout",
			)
		}
		return validateTables(layout.CurrentOnlyGraph.document().labeled())
	}
	if layout.CurrentOnlyGraph != nil {
		return configError(
			"the current_only nodes binding requires revision_chain current_only",
			"database_layout",
		)
	}
	if mode == LayoutBound && layout.FileGraph == nil {
		return configError(
			"bound layout requires a complete file_graph binding",
			"database_layout",
		)
	}
	if layout.resolvedContractVersion() != layoutContractVersion {
		return configError("unsupported layout contract version", "database_layout")
	}
	if layout.FileGraph == nil {
		return nil
	}
	return validateTables(layout.FileGraph.document().labeled())
}

func validateTables(tables []labeledTable) error {
	for _, table := range tables {
		if strings.TrimSpace(table.doc.Table) == "" {
			return configError(
				fmt.Sprintf("layout file_graph.%s.table must be a non-empty string", table.label),
				"database_layout",
			)
		}
		// 排序遍历：map 迭代序随机会让同一份错误配置报出不同的列名。
		for _, key := range slices.Sorted(maps.Keys(table.doc.Columns)) {
			if strings.TrimSpace(table.doc.Columns[key]) == "" {
				return configError(
					fmt.Sprintf(
						"layout file_graph.%s.columns.%s must be a non-empty string",
						table.label, key,
					),
					"database_layout",
				)
			}
		}
	}
	return nil
}
