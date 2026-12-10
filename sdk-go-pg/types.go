// Package holtfspg is a zero-FFI, zero-cgo Go thin client for the HoltFS
// PostgreSQL static-function kernel.
//
// Files live in PostgreSQL; external bytes live in object storage. The client
// speaks the kernel contract directly through pgx/v5 or database/sql, so the
// whole module compiles with CGO_ENABLED=0 on every supported platform.
package holtfspg

import "time"

// NodeKind is the kind of a workspace node.
type NodeKind string

const (
	NodeKindFile      NodeKind = "file"
	NodeKindDirectory NodeKind = "directory"
)

// RevisionChain is the history profile compiled into the kernel.
type RevisionChain string

const (
	RevisionChainFull        RevisionChain = "full"
	RevisionChainCurrentOnly RevisionChain = "current_only"
)

// StorageKind discriminates revision content storage.
type StorageKind string

const (
	StorageKindInline   StorageKind = "inline"
	StorageKindExternal StorageKind = "external"
)

// ContentOwnership states who owns external bytes.
type ContentOwnership string

const (
	ContentOwnershipManaged  ContentOwnership = "managed"
	ContentOwnershipBorrowed ContentOwnership = "borrowed"
)

// IntegrityStatus records how content was verified.
type IntegrityStatus string

const (
	IntegrityStatusVerified IntegrityStatus = "verified"
	IntegrityStatusDeclared IntegrityStatus = "declared"
)

// Node is a workspace node, mirroring the kernel `_node_json` payload.
type Node struct {
	ID                string   `json:"id"`
	WorkspaceID       string   `json:"workspace_id"`
	ParentID          *string  `json:"parent_id"`
	Name              string   `json:"name"`
	Kind              NodeKind `json:"kind"`
	CurrentRevisionID *string  `json:"current_revision_id"`
	DeletedAt         *string  `json:"deleted_at"`
	CreatedAt         string   `json:"created_at"`
	ModifiedAt        string   `json:"modified_at"`
}

// RevisionContent is the discriminated inline/external content payload.
//
// Exactly one of Text and ContentKey is set; pointers preserve the distinction
// between an absent field and a valid empty inline string.
type RevisionContent struct {
	Storage    StorageKind `json:"storage"`
	Text       *string     `json:"text,omitempty"`
	ContentKey *string     `json:"content_key,omitempty"`
}

// Revision is a committed revision on a full revision chain.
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
	CreatedAt        string           `json:"created_at"`
}

// ContentSnapshot is the current content on a current_only workspace.
type ContentSnapshot struct {
	NodeID           string           `json:"node_id"`
	Content          RevisionContent  `json:"content"`
	ContentHash      string           `json:"content_hash"`
	SizeBytes        int64            `json:"size_bytes"`
	MimeType         string           `json:"mime_type"`
	IntegrityStatus  IntegrityStatus  `json:"integrity_status"`
	ContentOwnership ContentOwnership `json:"content_ownership"`
	Actor            *string          `json:"actor"`
}

// CurrentContent is the two-state result of `op_read_current`.
type CurrentContent struct {
	Versioning       string           `json:"versioning"`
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
	CreatedAt        string           `json:"created_at"`
}

// writeResultWire is the union returned by `op_write_content` and
// `op_edit_text`: a revision on full profiles, or a node with
// `versioning: unversioned` on current_only.
type writeResultWire struct {
	Versioning        string           `json:"versioning"`
	ID                string           `json:"id"`
	NodeID            string           `json:"node_id"`
	WorkspaceID       string           `json:"workspace_id"`
	ParentID          *string          `json:"parent_id"`
	Name              string           `json:"name"`
	Kind              NodeKind         `json:"kind"`
	CurrentRevisionID *string          `json:"current_revision_id"`
	DeletedAt         *string          `json:"deleted_at"`
	CreatedAt         string           `json:"created_at"`
	ModifiedAt        string           `json:"modified_at"`
	BaseRevisionID    *string          `json:"base_revision_id"`
	Content           RevisionContent  `json:"content"`
	ContentHash       string           `json:"content_hash"`
	SizeBytes         int64            `json:"size_bytes"`
	MimeType          string           `json:"mime_type"`
	IntegrityStatus   IntegrityStatus  `json:"integrity_status"`
	ContentOwnership  ContentOwnership `json:"content_ownership"`
	Status            string           `json:"status"`
	Actor             *string          `json:"actor"`
}

func (w *writeResultWire) node(fallback *Node) *Node {
	if w.Versioning == "unversioned" {
		return &Node{
			ID:                w.ID,
			WorkspaceID:       w.WorkspaceID,
			ParentID:          w.ParentID,
			Name:              w.Name,
			Kind:              w.Kind,
			CurrentRevisionID: w.CurrentRevisionID,
			DeletedAt:         w.DeletedAt,
			CreatedAt:         w.CreatedAt,
			ModifiedAt:        w.ModifiedAt,
		}
	}
	if fallback == nil {
		return nil
	}
	updated := *fallback
	revisionID := w.ID
	updated.CurrentRevisionID = &revisionID
	return &updated
}

// NodeEntry is one directory entry with its absolute path.
type NodeEntry struct {
	Node Node   `json:"node"`
	Path string `json:"path"`
}

// GrepHit is one grep hit.
type GrepHit struct {
	Node       Node   `json:"node"`
	Path       string `json:"path"`
	LineNumber int64  `json:"line_number"`
	Line       string `json:"line"`
}

// NodeStat is the result of Stat.
type NodeStat struct {
	Node              Node              `json:"node"`
	Path              string            `json:"path"`
	SizeBytes         int64             `json:"size_bytes"`
	MimeType          string            `json:"mime_type"`
	CurrentRevisionID *string           `json:"current_revision_id"`
	IntegrityStatus   *IntegrityStatus  `json:"integrity_status"`
	ContentOwnership  *ContentOwnership `json:"content_ownership"`
}

// OpEntry is one operation-log entry.
type OpEntry struct {
	LogID          string  `json:"log_id"`
	WorkspaceID    string  `json:"workspace_id"`
	NodeID         *string `json:"node_id"`
	Op             string  `json:"op"`
	Actor          *string `json:"actor"`
	IdempotencyKey *string `json:"idempotency_key"`
	FromRevisionID *string `json:"from_revision_id"`
	ToRevisionID   *string `json:"to_revision_id"`
	Detail         any     `json:"detail"`
	CreatedAt      string  `json:"created_at"`
}

// Actor is the actor identity embedded in coordination payloads.
type Actor struct {
	ID string `json:"id"`
}

// StagedOperation is a staged mutation payload accepted by `op_append_staged`.
type StagedOperation struct {
	Op          string          `json:"op"`
	Path        string          `json:"path,omitempty"`
	Revision    *StagedRevision `json:"revision,omitempty"`
	Parents     bool            `json:"parents,omitempty"`
	Source      string          `json:"source,omitempty"`
	Destination string          `json:"destination,omitempty"`
	Recursive   bool            `json:"recursive,omitempty"`
}

// StagedRevision is the revision payload embedded in a staged write.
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

// StagedOpRecord is one recorded staged operation.
type StagedOpRecord struct {
	OpID               string          `json:"op_id"`
	SessionID          string          `json:"session_id"`
	Ordinal            int64           `json:"ordinal"`
	Operation          StagedOperation `json:"operation"`
	ContentKey         *string         `json:"content_key"`
	RequestFingerprint string          `json:"request_fingerprint"`
	CreatedAt          string          `json:"created_at"`
}

// StagedOpResult is one applied operation inside a staged commit.
type StagedOpResult struct {
	OpID          string  `json:"op_id"`
	Ordinal       int64   `json:"ordinal"`
	NodeID        *string `json:"node_id"`
	RevisionID    *string `json:"revision_id"`
	AffectedNodes int64   `json:"affected_nodes"`
}

// StagedCommit is the committed result of a staging session.
type StagedCommit struct {
	SessionID   string           `json:"session_id"`
	Operations  []StagedOpResult `json:"operations"`
	CommittedAt string           `json:"committed_at"`
}

// StagingSessionInfo is the persisted staging-session snapshot.
type StagingSessionInfo struct {
	ID                 string        `json:"id"`
	WorkspaceID        string        `json:"workspace_id"`
	Status             string        `json:"status"`
	Actor              *Actor        `json:"actor"`
	IdempotencyKey     *string       `json:"idempotency_key"`
	RequestFingerprint string        `json:"request_fingerprint"`
	ExpiresAt          string        `json:"expires_at"`
	Result             *StagedCommit `json:"result"`
	CreatedAt          string        `json:"created_at"`
	FinalizedAt        *string       `json:"finalized_at"`
}

// UploadRequest is the persisted upload-request snapshot.
type UploadRequest struct {
	ID                 string              `json:"id"`
	WorkspaceID        string              `json:"workspace_id"`
	Path               string              `json:"path"`
	StagingKey         string              `json:"staging_key"`
	ExpectedHash       string              `json:"expected_hash"`
	ExpectedSize       int64               `json:"expected_size"`
	MimeType           string              `json:"mime_type"`
	BaseRevisionID     *string             `json:"base_revision_id"`
	Status             string              `json:"status"`
	Actor              *Actor              `json:"actor"`
	IdempotencyKey     *string             `json:"idempotency_key"`
	RequestFingerprint string              `json:"request_fingerprint"`
	ExpiresAt          string              `json:"expires_at"`
	Result             *StoredUploadResult `json:"result"`
	CreatedAt          string              `json:"created_at"`
	FinalizedAt        *string             `json:"finalized_at"`
}

// UploadCommit is the committed result of an upload request.
type UploadCommit struct {
	UploadID    string  `json:"upload_id"`
	NodeID      string  `json:"node_id"`
	RevisionID  *string `json:"revision_id"`
	CommittedAt string  `json:"committed_at"`
}

// CurrentOnlyWriteReceipt is the versioned write receipt used on current_only.
type CurrentOnlyWriteReceipt struct {
	Version int64 `json:"version"`
	Node    Node  `json:"node"`
}

// StoredUploadResult is the flat upload result; CurrentOnlyResult appears only
// on current_only layouts.
type StoredUploadResult struct {
	UploadCommit
	CurrentOnlyResult *CurrentOnlyWriteReceipt `json:"current_only_result,omitempty"`
}

// UploadTicket is the presigned upload instruction returned by RequestUpload.
type UploadTicket struct {
	UploadID  string            `json:"upload_id"`
	URL       string            `json:"url"`
	Headers   map[string]string `json:"headers"`
	ExpiresAt string            `json:"expires_at"`
}

// Savepoint is a serialized undo watermark.
type Savepoint struct {
	Workspace string `json:"workspace"`
	Watermark string `json:"watermark"`
	CreatedAt string `json:"created_at"`
}

// ConflictPolicy selects undo conflict handling.
type ConflictPolicy string

const (
	ConflictPolicySkip  ConflictPolicy = "skip"
	ConflictPolicyAbort ConflictPolicy = "abort"
)

// RevertedOp is one compensated operation.
type RevertedOp struct {
	SourceLogID                string  `json:"source_log_id"`
	Op                         string  `json:"op"`
	NodeID                     *string `json:"node_id"`
	CompensationIDempotencyKey *string `json:"compensation_idempotency_key"`
}

// UndoConflict is one operation that could not be compensated.
type UndoConflict struct {
	SourceLogID string  `json:"source_log_id"`
	Op          string  `json:"op"`
	NodeID      *string `json:"node_id"`
	Expected    string  `json:"expected"`
	Actual      string  `json:"actual"`
}

// UndoReport is the result of UndoTo.
type UndoReport struct {
	Reverted  []RevertedOp   `json:"reverted"`
	Conflicts []UndoConflict `json:"conflicts"`
	Completed bool           `json:"completed"`
}

// AdoptPolicy controls how an adopted object is verified.
type AdoptPolicy struct {
	Mode      string `json:"mode"`
	SHA256    string `json:"sha256,omitempty"`
	SizeBytes int64  `json:"sizeBytes,omitempty"`
}

// AdoptPolicyVerify verifies the adopted object by downloading and hashing it.
func AdoptPolicyVerify() AdoptPolicy {
	return AdoptPolicy{Mode: "verify"}
}

// AdoptPolicyDeclare trusts a caller-provided digest and size.
func AdoptPolicyDeclare(sha256 string, sizeBytes int64) AdoptPolicy {
	return AdoptPolicy{Mode: "declare", SHA256: sha256, SizeBytes: sizeBytes}
}

// LocatorKind discriminates managed and borrowed object locators.
type LocatorKind string

const (
	LocatorKindManaged  LocatorKind = "managed"
	LocatorKindBorrowed LocatorKind = "borrowed"
)

// ObjectLocator locates an object. Managed keys gain the configured prefix;
// borrowed keys never do.
type ObjectLocator struct {
	Kind       LocatorKind
	LogicalKey string
	ObjectKey  string
}

// ManagedLocator builds a managed locator for a logical key.
func ManagedLocator(logicalKey string) ObjectLocator {
	return ObjectLocator{Kind: LocatorKindManaged, LogicalKey: logicalKey}
}

// BorrowedLocator builds a borrowed locator for a host-owned object key.
func BorrowedLocator(objectKey string) ObjectLocator {
	return ObjectLocator{Kind: LocatorKindBorrowed, ObjectKey: objectKey}
}

// StorageCapabilities declares what a backend supports.
type StorageCapabilities struct {
	Get        bool `json:"get"`
	Put        bool `json:"put"`
	List       bool `json:"list"`
	PresignGet bool `json:"presign_get"`
	PresignPut bool `json:"presign_put"`
}

// StorageObject is one listed object.
type StorageObject struct {
	Key          string    `json:"key"`
	SizeBytes    int64     `json:"size_bytes"`
	LastModified time.Time `json:"last_modified"`
}

// PresignCapabilities is the presign subset surfaced by Capabilities.
type PresignCapabilities struct {
	Get bool `json:"get"`
	Put bool `json:"put"`
}

// Capabilities is the kernel plus storage capability snapshot discovered at
// open time.
type Capabilities struct {
	RevisionChain         RevisionChain       `json:"revision_chain"`
	Presign               PresignCapabilities `json:"presign"`
	KernelVersion         string              `json:"kernel_version"`
	KernelContractVersion int64               `json:"kernel_contract_version"`
	LayoutMode            string              `json:"layout_mode"`
	LayoutContractVersion int64               `json:"layout_contract_version"`
	LayoutFingerprint     string              `json:"layout_fingerprint"`
	SchemaVersion         int64               `json:"schema_version"`
}

// FileContent is materialized file bytes plus metadata.
type FileContent struct {
	Data     []byte
	MimeType string
	Inline   bool
}

// GcFailure records one object that could not be deleted.
type GcFailure struct {
	Key   string
	Error error
}

// GcReport is the outcome of GCOrphans.
type GcReport struct {
	ScannedObjects   int64       `json:"scanned_objects"`
	EligibleObjects  int64       `json:"eligible_objects"`
	ProtectedObjects int64       `json:"protected_objects"`
	DeletedKeys      []string    `json:"deleted_keys"`
	WouldDeleteKeys  []string    `json:"would_delete_keys"`
	Failures         []GcFailure `json:"-"`
}
