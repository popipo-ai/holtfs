//go:build linux && amd64 && cgo

package holtfs

import (
	"encoding/json"
	"time"
)

// NodeKind is the stable file-tree node discriminator.
type NodeKind string

const (
	NodeFile      NodeKind = "file"
	NodeDirectory NodeKind = "directory"
)

// Storage is the committed content representation.
type Storage string

const (
	StorageInline   Storage = "inline"
	StorageExternal Storage = "external"
)

// IntegrityStatus describes how a content digest was established.
type IntegrityStatus string

const (
	IntegrityVerified IntegrityStatus = "verified"
	IntegrityDeclared IntegrityStatus = "declared"
)

// ContentOwnership controls whether orphan collection may remove an object.
type ContentOwnership string

const (
	OwnershipManaged  ContentOwnership = "managed"
	OwnershipBorrowed ContentOwnership = "borrowed"
)

// Node is stable file-tree metadata. File contents are fetched separately with Read.
type Node struct {
	ID                string     `json:"id"`
	WorkspaceID       string     `json:"workspace_id"`
	ParentID          *string    `json:"parent_id"`
	Name              string     `json:"name"`
	Kind              NodeKind   `json:"kind"`
	CurrentRevisionID *string    `json:"current_revision_id"`
	DeletedAt         *time.Time `json:"deleted_at"`
	CreatedAt         time.Time  `json:"created_at"`
	ModifiedAt        time.Time  `json:"modified_at"`
}

// RevisionContent is either inline UTF-8 text or an external object key.
type RevisionContent struct {
	Storage    Storage `json:"storage"`
	Text       string  `json:"text,omitempty"`
	ContentKey string  `json:"content_key,omitempty"`
}

// Revision is an immutable committed content version.
type Revision struct {
	ID               string           `json:"id"`
	NodeID           string           `json:"node_id"`
	BaseRevisionID   *string          `json:"base_revision_id"`
	Content          RevisionContent  `json:"content"`
	ContentHash      string           `json:"content_hash"`
	SizeBytes        int64            `json:"size_bytes"`
	MimeType         string           `json:"mime_type"`
	IntegrityStatus  IntegrityStatus  `json:"integrity_status"`
	ContentOwnership ContentOwnership `json:"content_ownership"`
	Status           string           `json:"status"`
	Actor            *string          `json:"actor"`
	CreatedAt        time.Time        `json:"created_at"`
}

// NodeEntry is one list or find result without file content.
type NodeEntry struct {
	Node Node   `json:"node"`
	Path string `json:"path"`
}

// GrepHit is a one-based line match.
type GrepHit struct {
	Node       Node   `json:"node"`
	Path       string `json:"path"`
	LineNumber uint64 `json:"line_number"`
	Line       string `json:"line"`
}

// NodeStat combines node identity with current revision metadata.
type NodeStat struct {
	Node              Node              `json:"node"`
	Path              string            `json:"path"`
	SizeBytes         int64             `json:"size_bytes"`
	MimeType          string            `json:"mime_type"`
	CurrentRevisionID *string           `json:"current_revision_id"`
	IntegrityStatus   *IntegrityStatus  `json:"integrity_status"`
	ContentOwnership  *ContentOwnership `json:"content_ownership"`
}

// OpEntry is one append-only audit record.
type OpEntry struct {
	LogID          string          `json:"log_id"`
	WorkspaceID    string          `json:"workspace_id"`
	NodeID         *string         `json:"node_id"`
	Operation      string          `json:"op"`
	Actor          *string         `json:"actor"`
	IdempotencyKey *string         `json:"idempotency_key"`
	FromRevisionID *string         `json:"from_revision_id"`
	ToRevisionID   *string         `json:"to_revision_id"`
	Detail         json.RawMessage `json:"detail"`
	CreatedAt      time.Time       `json:"created_at"`
}

// Actor is the persisted creator identity contained in lifecycle snapshots.
type Actor struct {
	ID string `json:"id"`
}

// StagedRevision is the immutable revision request stored outside the visible tree.
type StagedRevision struct {
	BaseRevisionID   *string          `json:"base_revision_id"`
	Content          RevisionContent  `json:"content"`
	ContentHash      string           `json:"content_hash"`
	SizeBytes        int64            `json:"size_bytes"`
	MimeType         string           `json:"mime_type"`
	IntegrityStatus  IntegrityStatus  `json:"integrity_status"`
	ContentOwnership ContentOwnership `json:"content_ownership"`
	Status           string           `json:"status"`
	Operation        string           `json:"operation"`
}

// StagedOperation is one restricted operation awaiting atomic commit.
type StagedOperation struct {
	Kind        string          `json:"op"`
	Path        string          `json:"path,omitempty"`
	Source      string          `json:"source,omitempty"`
	Destination string          `json:"destination,omitempty"`
	Parents     bool            `json:"parents,omitempty"`
	Recursive   bool            `json:"recursive,omitempty"`
	Revision    *StagedRevision `json:"revision,omitempty"`
}

// StagedOpRecord is one persisted operation in a staging session.
type StagedOpRecord struct {
	OperationID        string          `json:"op_id"`
	SessionID          string          `json:"session_id"`
	Ordinal            uint64          `json:"ordinal"`
	Operation          StagedOperation `json:"operation"`
	ContentKey         *string         `json:"content_key"`
	RequestFingerprint string          `json:"request_fingerprint"`
	CreatedAt          time.Time       `json:"created_at"`
}

// StagedOpResult is the committed result of one staged operation.
type StagedOpResult struct {
	OperationID   string  `json:"op_id"`
	Ordinal       uint64  `json:"ordinal"`
	NodeID        *string `json:"node_id"`
	RevisionID    *string `json:"revision_id"`
	AffectedNodes uint64  `json:"affected_nodes"`
}

// StagedCommit is the replayable atomic staging result.
type StagedCommit struct {
	SessionID   string           `json:"session_id"`
	Operations  []StagedOpResult `json:"operations"`
	CommittedAt time.Time        `json:"committed_at"`
}

// StagingSessionInfo is a persisted session snapshot.
type StagingSessionInfo struct {
	ID                 string        `json:"id"`
	WorkspaceID        string        `json:"workspace_id"`
	Status             string        `json:"status"`
	Actor              *Actor        `json:"actor"`
	IdempotencyKey     *string       `json:"idempotency_key"`
	RequestFingerprint string        `json:"request_fingerprint"`
	ExpiresAt          time.Time     `json:"expires_at"`
	Result             *StagedCommit `json:"result"`
	CreatedAt          time.Time     `json:"created_at"`
	FinalizedAt        *time.Time    `json:"finalized_at"`
}

// UploadTicket authorizes one direct object upload before FinalizeUpload.
type UploadTicket struct {
	UploadID  string            `json:"upload_id"`
	URL       string            `json:"url"`
	Headers   map[string]string `json:"headers"`
	ExpiresAt time.Time         `json:"expires_at"`
}

// GcFailure records one object deletion error while collection continues.
type GcFailure struct {
	Key   string  `json:"key"`
	Error FsError `json:"error"`
}

// GcReport is the exact result of an orphan collection pass.
type GcReport struct {
	ScannedObjects   uint64      `json:"scanned_objects"`
	EligibleObjects  uint64      `json:"eligible_objects"`
	ProtectedObjects uint64      `json:"protected_objects"`
	DeletedKeys      []string    `json:"deleted_keys"`
	WouldDeleteKeys  []string    `json:"would_delete_keys"`
	Failures         []GcFailure `json:"failures"`
}

// GcOptions controls one bounded orphan scan.
type GcOptions struct {
	GracePeriod time.Duration
	BatchSize   uint64
	DryRun      bool
}

// RevisionChain is the bound layout's revision-chain profile (spec 0019 / schema/0005).
type RevisionChain string

const (
	// RevisionFull keeps the complete revision chain (default; the pre-0.2 contract).
	RevisionFull RevisionChain = "full"
	// RevisionCurrentOnly carries current content on the node row without history
	// (bound + layout contract v2): CAS, undo, and history report unsupported.
	RevisionCurrentOnly RevisionChain = "current_only"
)

// PresignSupport reports the storage backend's presign capabilities.
type PresignSupport struct {
	Get bool `json:"get"`
	Put bool `json:"put"`
}

// Capabilities is the workspace's capability declaration, synthesized once at open
// from the validated layout and the storage backend (spec 0019 §6). Consult it before
// relying on CAS, undo/history, or presigned uploads.
type Capabilities struct {
	RevisionChain RevisionChain  `json:"revision_chain"`
	Presign       PresignSupport `json:"presign"`
}

// Savepoint is a serializable session watermark token (spec 0013). The host may persist it
// and rebuild it across processes; undoTo consumes the same JSON shape verbatim.
type Savepoint struct {
	Workspace string    `json:"workspace"`
	Watermark string    `json:"watermark"`
	CreatedAt time.Time `json:"created_at"`
}

// ConflictPolicy selects how UndoTo handles a node whose current state no longer matches the
// post-state implied by the ops after the watermark.
type ConflictPolicy string

const (
	// ConflictSkip records the conflict in the report and compensates the rest (default).
	ConflictSkip ConflictPolicy = "skip"
	// ConflictAbort rolls the whole batch back on the first conflict.
	ConflictAbort ConflictPolicy = "abort"
)

// RevertedOp records one completed compensation.
type RevertedOp struct {
	SourceLogID                string  `json:"source_log_id"`
	Operation                  string  `json:"op"`
	NodeID                     *string `json:"node_id"`
	CompensationIdempotencyKey *string `json:"compensation_idempotency_key"`
}

// UndoConflict records one op whose target drifted from the expected post-state.
type UndoConflict struct {
	SourceLogID string  `json:"source_log_id"`
	Operation   string  `json:"op"`
	NodeID      *string `json:"node_id"`
	Expected    string  `json:"expected"`
	Actual      string  `json:"actual"`
}

// UndoReport is the exact outcome of one UndoTo batch. Completed is false with non-empty
// Conflicts on a partial (skip) or fully rolled-back (abort) batch.
type UndoReport struct {
	Reverted  []RevertedOp   `json:"reverted"`
	Conflicts []UndoConflict `json:"conflicts"`
	Completed bool           `json:"completed"`
}
