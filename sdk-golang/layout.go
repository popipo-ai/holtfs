//go:build linux && amd64 && cgo

package holtfs

import "encoding/json"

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
	Mode      LayoutMode
	FileGraph *FileGraphBinding
}

// FileGraphBinding is the relational closure nodes + revisions +
// revision_metadata: all three tables must be bound together (ADR-0011).
type FileGraphBinding struct {
	Nodes            NodeTableBinding
	Revisions        RevisionTableBinding
	RevisionMetadata MetadataTableBinding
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
	FileGraph       *fileGraphDocument `json:"file_graph,omitempty"`
}

type fileGraphDocument struct {
	Nodes            nodeTableDocument     `json:"nodes"`
	Revisions        revisionTableDocument `json:"revisions"`
	RevisionMetadata metaTableDocument     `json:"revision_metadata"`
}

type nodeTableDocument struct {
	Table   string            `json:"table"`
	Columns map[string]string `json:"columns"`
}

type revisionTableDocument struct {
	Table   string            `json:"table"`
	Columns map[string]string `json:"columns"`
}

type metaTableDocument struct {
	Table   string            `json:"table"`
	Columns map[string]string `json:"columns"`
}

// marshal renders the layout document in the exact serde shape consumed by
// holtfs-core (single source of truth for validation; the Rust side revalidates
// everything at open).
func (layout DatabaseLayout) marshal() (string, error) {
	mode := layout.Mode
	if mode == "" {
		mode = LayoutManaged
	}
	document := layoutDocument{
		Mode:            mode,
		ContractVersion: 1,
	}
	if layout.FileGraph != nil {
		graph := layout.FileGraph
		document.FileGraph = &fileGraphDocument{
			Nodes: nodeTableDocument{
				Table: graph.Nodes.Table,
				Columns: map[string]string{
					"id":                  graph.Nodes.Columns.ID,
					"workspace_id":        graph.Nodes.Columns.WorkspaceID,
					"parent_id":           graph.Nodes.Columns.ParentID,
					"name":                graph.Nodes.Columns.Name,
					"kind":                graph.Nodes.Columns.Kind,
					"current_revision_id": graph.Nodes.Columns.CurrentRevisionID,
					"deleted_at":          graph.Nodes.Columns.DeletedAt,
					"created_at":          graph.Nodes.Columns.CreatedAt,
					"modified_at":         graph.Nodes.Columns.ModifiedAt,
				},
			},
			Revisions: revisionTableDocument{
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
			},
			RevisionMetadata: metaTableDocument{
				Table: graph.RevisionMetadata.Table,
				Columns: map[string]string{
					"revision_id":       graph.RevisionMetadata.Columns.RevisionID,
					"integrity_status":  graph.RevisionMetadata.Columns.IntegrityStatus,
					"content_ownership": graph.RevisionMetadata.Columns.ContentOwnership,
					"created_at":        graph.RevisionMetadata.Columns.CreatedAt,
				},
			},
		}
	}
	encoded, err := json.Marshal(document)
	if err != nil {
		return "", err
	}
	return string(encoded), nil
}

// validate performs the Go-side completeness checks before crossing the FFI;
// the Rust core revalidates everything at open (identifier grammar, reserved
// words, closure completeness).
func (layout DatabaseLayout) validate() error {
	if layout.Mode == LayoutBound && layout.FileGraph == nil {
		return configError(
			"bound layout requires a complete file_graph binding",
			"database_layout",
		)
	}
	if layout.Mode == LayoutManaged && layout.FileGraph != nil {
		return configError(
			"managed layout must not declare file_graph bindings",
			"database_layout",
		)
	}
	if layout.Mode != "" && layout.Mode != LayoutManaged && layout.Mode != LayoutBound {
		return configError("layout mode must be managed or bound", "database_layout")
	}
	return nil
}
