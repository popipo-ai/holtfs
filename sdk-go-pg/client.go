package holtfspg

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	"github.com/jackc/pgx/v5"
)

// Limits mirrors the runtime defaults of `holtfs_core::Limits`.
type Limits struct {
	MaxFileSize          int64
	MaxNodesPerWorkspace int64
	MaxFindResults       int64
	MaxGrepResults       int64
	MaxOutputBytes       int64
}

type resolvedLimits struct {
	maxFileSize          int64
	maxNodesPerWorkspace int64
	maxFindResults       int64
	maxGrepResults       int64
	maxOutputBytes       int64
}

// Config is accepted by Open.
type Config struct {
	Executor        Executor
	WorkspaceID     string
	Actor           string
	Schema          string
	Storage         StorageBackend
	InlineThreshold *int64
	Limits          Limits
}

// WriteOptions carries per-write CAS base, MIME type and idempotency key.
type WriteOptions struct {
	BaseRevisionID *string
	MimeType       string
	IdempotencyKey string
}

// GrepOptions controls grep.
type GrepOptions struct {
	IgnoreCase bool
	Limit      int64
}

// UndoToOptions controls UndoTo.
type UndoToOptions struct {
	OnConflict     ConflictPolicy
	IdempotencyKey string
}

// UploadOptions describes a presigned upload request.
type UploadOptions struct {
	ExpectedSha256 string
	ExpectedSize   int64
	MimeType       string
	TTLMs          int64
	BaseRevisionID *string
	IdempotencyKey string
}

// GcOptions controls GCOrphans.
type GcOptions struct {
	GracePeriodMs int64
	BatchSize     int64
	DryRun        bool
}

const (
	maxReferenceKeyBatch = 256
	objectLease          = 10 * time.Minute
	stagingLease         = time.Hour
)

// Client is the L1 semantic client over the HoltFS PostgreSQL kernel.
type Client struct {
	executor        Executor
	counter         *SavepointCounter
	workspace       string
	actor           string
	schemaQuoted    string
	storage         StorageBackend
	inlineThreshold int64
	limits          resolvedLimits
	capabilities    Capabilities
	ownedStaging    sync.Map
}

type writeTarget struct {
	existing *Node
	parentID *string
	name     string
}

// Open builds a client and performs the read-only capabilities() handshake.
func Open(ctx context.Context, config Config) (*Client, error) {
	if config.Executor == nil {
		return nil, invalidInputError("executor is required", "executor")
	}
	workspace, err := ValidateUUID(config.WorkspaceID, "workspace_id")
	if err != nil {
		return nil, err
	}
	actor, err := ValidateActor(config.Actor)
	if err != nil {
		return nil, err
	}
	schema := config.Schema
	if schema == "" {
		schema = "holtfs"
	}
	schema, err = ValidateSchemaName(schema)
	if err != nil {
		return nil, err
	}
	schemaQuoted, err := QuotePgIdent(schema)
	if err != nil {
		return nil, err
	}
	storage := config.Storage
	if storage == nil {
		storage = NewMemoryStorage(MemoryStorageOptions{})
	}
	inlineThreshold := int64(65536)
	if config.InlineThreshold != nil {
		if *config.InlineThreshold < 0 {
			return nil, invalidInputError("inline threshold must be a non-negative integer", "inline_threshold")
		}
		inlineThreshold = *config.InlineThreshold
	}
	client := &Client{
		executor:        config.Executor,
		counter:         &SavepointCounter{},
		workspace:       workspace,
		actor:           actor,
		schemaQuoted:    schemaQuoted,
		storage:         storage,
		inlineThreshold: inlineThreshold,
		limits:          resolveLimits(config.Limits),
		capabilities:    placeholderCapabilities(storage),
	}
	capabilities, err := client.handshake(ctx)
	if err != nil {
		return nil, err
	}
	client.capabilities = capabilities
	return client, nil
}

// Capabilities returns the kernel and storage capabilities discovered at open.
func (c *Client) Capabilities() Capabilities { return c.capabilities }

// WorkspaceID returns the bound workspace identifier.
func (c *Client) WorkspaceID() string { return c.workspace }

// Actor returns the actor identity written by every mutation.
func (c *Client) Actor() string { return c.actor }

// WithTx binds a host transaction. Every kernel call on the returned client
// runs inside `SAVEPOINT holtfs_op_<seq>`.
func (c *Client) WithTx(executor Executor) *Client {
	return &Client{
		executor:        executor,
		counter:         c.counter,
		workspace:       c.workspace,
		actor:           c.actor,
		schemaQuoted:    c.schemaQuoted,
		storage:         c.storage,
		inlineThreshold: c.inlineThreshold,
		limits:          c.limits,
		capabilities:    c.capabilities,
	}
}

// WithPgxTx binds a host pgx.Tx.
func (c *Client) WithPgxTx(tx pgx.Tx) *Client {
	return c.WithTx(PgxTxExecutor(tx))
}

// WithSQLTx binds a host *sql.Tx.
func (c *Client) WithSQLTx(tx *sql.Tx) *Client {
	return c.WithTx(StdSQLTxExecutor(tx))
}

// ------------------------------------------------------------------
// Reads
// ------------------------------------------------------------------

// Stat returns type, size, MIME and revision facts for one path.
func (c *Client) Stat(ctx context.Context, path string) (*NodeStat, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if normalized == "/" {
		return nil, newError(
			"invalid_path",
			"the workspace root has no node; list it instead",
			stringPointer("call List(\"/\") to enumerate root children"),
			&normalized,
			stringPointer("workspace_path"),
			false,
		)
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return nil, err
	}
	if node.Kind == NodeKindDirectory {
		return &NodeStat{Node: *node, Path: normalized}, nil
	}
	current, err := c.readCurrent(ctx, node.ID)
	if err != nil {
		return nil, err
	}
	stat := &NodeStat{
		Node:             *node,
		Path:             normalized,
		SizeBytes:        current.SizeBytes,
		MimeType:         current.MimeType,
		IntegrityStatus:  &current.IntegrityStatus,
		ContentOwnership: &current.ContentOwnership,
	}
	if current.Versioning == "versioned" {
		revisionID := current.ID
		stat.CurrentRevisionID = &revisionID
	}
	return stat, nil
}

// List returns the entries of a directory. An empty path means `/`.
func (c *Client) List(ctx context.Context, path string) ([]NodeEntry, error) {
	if path == "" {
		path = "/"
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	var parent any
	if normalized != "/" {
		node, resolveErr := c.resolveNode(ctx, normalized, false)
		if resolveErr != nil {
			return nil, resolveErr
		}
		if node.Kind != NodeKindDirectory {
			return nil, wrongKindError(normalized + " is not a directory")
		}
		parent = node.ID
	}
	var entries []NodeEntry
	if err := c.callJSON(ctx, "list_children", "op_list_children", "$1, $2", []any{c.workspace, parent}, &entries); err != nil {
		return nil, err
	}
	return entries, nil
}

// Read materializes a file's bytes.
func (c *Client) Read(ctx context.Context, path string) (*FileContent, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if normalized == "/" {
		return nil, newError(
			"is_directory",
			"the workspace root is a directory",
			stringPointer("use List(\"/\") instead of Read"),
			&normalized,
			stringPointer("node_kind"),
			false,
		)
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return nil, err
	}
	return c.readNode(ctx, node)
}

func (c *Client) readNode(ctx context.Context, node *Node) (*FileContent, error) {
	if node.Kind != NodeKindFile {
		return nil, newError(
			"is_directory",
			node.Name+" is a directory",
			stringPointer("use List() instead of Read()"),
			nil,
			stringPointer("node_kind"),
			false,
		)
	}
	current, err := c.readCurrent(ctx, node.ID)
	if err != nil {
		return nil, err
	}
	return c.materializeContent(ctx, current)
}

func (c *Client) materializeContent(ctx context.Context, current *CurrentContent) (*FileContent, error) {
	if current.Content.Storage == StorageKindInline {
		text := ""
		if current.Content.Text != nil {
			text = *current.Content.Text
		}
		return &FileContent{Data: []byte(text), MimeType: current.MimeType, Inline: true}, nil
	}
	if !c.storage.Capabilities().Get {
		return nil, unsupportedError("storage_get", "this storage backend cannot read objects")
	}
	key := ""
	if current.Content.ContentKey != nil {
		key = *current.Content.ContentKey
	}
	data, err := c.storage.Get(ctx, locatorForContent(key, current.ContentOwnership))
	if err != nil {
		return nil, err
	}
	return &FileContent{Data: data, MimeType: current.MimeType, Inline: false}, nil
}

// Find returns entries whose basename matches a glob. Empty under means `/`
// and an empty glob means `*`.
func (c *Client) Find(ctx context.Context, under, glob string) ([]NodeEntry, error) {
	if under == "" {
		under = "/"
	}
	if glob == "" {
		glob = "*"
	}
	path, err := ValidateWorkspacePath(under)
	if err != nil {
		return nil, err
	}
	pattern, err := ValidateNameGlob(glob)
	if err != nil {
		return nil, err
	}
	var parent any
	if path != "/" {
		node, resolveErr := c.resolveNode(ctx, path, false)
		if resolveErr != nil {
			return nil, resolveErr
		}
		parent = node.ID
	}
	var entries []NodeEntry
	err = c.callJSON(
		ctx,
		"find",
		"op_find",
		"$1, $2, $3, $4",
		[]any{c.workspace, parent, pattern, c.limits.maxFindResults},
		&entries,
	)
	if err != nil {
		return nil, err
	}
	return entries, nil
}

// Grep searches file content under a path. Empty under means `/`.
func (c *Client) Grep(ctx context.Context, pattern, under string, options GrepOptions) ([]GrepHit, error) {
	needle, err := ValidateGrepPattern(pattern)
	if err != nil {
		return nil, err
	}
	if under == "" {
		under = "/"
	}
	path, err := ValidateWorkspacePath(under)
	if err != nil {
		return nil, err
	}
	limit := options.Limit
	if limit == 0 {
		limit = c.limits.maxGrepResults
	}
	if _, err := positiveLimit(limit, "max_grep_results"); err != nil {
		return nil, err
	}
	var parent any
	if path != "/" {
		node, resolveErr := c.resolveNode(ctx, path, false)
		if resolveErr != nil {
			return nil, resolveErr
		}
		parent = node.ID
	}
	var hits []GrepHit
	err = c.callJSON(
		ctx,
		"grep",
		"op_grep",
		"$1, $2, $3, $4, $5, $6",
		[]any{c.workspace, parent, needle, options.IgnoreCase, limit, c.limits.maxOutputBytes},
		&hits,
	)
	if err != nil {
		return nil, err
	}
	return hits, nil
}

// Log reads the operation log. An empty path means the whole workspace; a
// non-positive limit defaults to 100.
func (c *Client) Log(ctx context.Context, path string, limit int64) ([]OpEntry, error) {
	if limit < 0 {
		return nil, invalidInputError("log_limit must be a positive integer", "log_limit")
	}
	if limit == 0 {
		limit = 100
	}
	filter := map[string]any{"limit": limit}
	if path != "" {
		normalized, err := ValidateWorkspacePath(path)
		if err != nil {
			return nil, err
		}
		node, err := c.resolveNode(ctx, normalized, false)
		if err != nil {
			return nil, err
		}
		filter["node_id"] = node.ID
	}
	filterJSON, err := marshalJSONString(filter)
	if err != nil {
		return nil, err
	}
	var entries []OpEntry
	if err := c.callJSON(ctx, "query_ops", "op_query_ops", "$1, $2::jsonb", []any{c.workspace, filterJSON}, &entries); err != nil {
		return nil, err
	}
	return entries, nil
}

// ReadRevision reads one committed revision and enforces workspace ownership.
func (c *Client) ReadRevision(ctx context.Context, revisionID string) (*Revision, error) {
	if c.capabilities.RevisionChain == RevisionChainCurrentOnly {
		return nil, unsupportedError(
			"revision_chain",
			"ReadRevision is not available: this workspace has no revision chain",
		)
	}
	identifier, err := ValidateUUID(revisionID, "revision_id")
	if err != nil {
		return nil, err
	}
	var revision Revision
	if err := c.callJSON(ctx, "read_revision", "op_read_revision", "$1", []any{identifier}, &revision); err != nil {
		return nil, err
	}
	if err := c.assertNodeInWorkspace(ctx, revision.NodeID); err != nil {
		return nil, err
	}
	return &revision, nil
}

// ReadRevisionContent materializes one revision's bytes.
func (c *Client) ReadRevisionContent(ctx context.Context, revisionID string) ([]byte, error) {
	revision, err := c.ReadRevision(ctx, revisionID)
	if err != nil {
		return nil, err
	}
	if revision.Content.Storage == StorageKindInline {
		text := ""
		if revision.Content.Text != nil {
			text = *revision.Content.Text
		}
		return []byte(text), nil
	}
	if !c.storage.Capabilities().Get {
		return nil, unsupportedError("storage_get", "this storage backend cannot read objects")
	}
	key := ""
	if revision.Content.ContentKey != nil {
		key = *revision.Content.ContentKey
	}
	return c.storage.Get(ctx, locatorForContent(key, revision.ContentOwnership))
}

// ------------------------------------------------------------------
// Writes
// ------------------------------------------------------------------

// Write replaces a file's entire content.
func (c *Client) Write(ctx context.Context, path string, data []byte, options WriteOptions) (*Node, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if normalized == "/" {
		return nil, newError(
			"invalid_path",
			"the workspace root cannot be written as a file",
			stringPointer("write below a directory, e.g. `/notes/a.md`"),
			&normalized,
			stringPointer("workspace_path"),
			false,
		)
	}
	if err := c.validateBase(options.BaseRevisionID); err != nil {
		return nil, err
	}
	if err := c.rejectCurrentOnlyBase(options.BaseRevisionID, "Write"); err != nil {
		return nil, err
	}
	revision, err := c.prepareRevision(normalized, data, options)
	if err != nil {
		return nil, err
	}
	key := options.IdempotencyKey
	semantic := ""
	if key != "" {
		semantic, err = writeAtPathFingerprint(normalized, revision, c.workspace)
		if err != nil {
			return nil, err
		}
	}
	if c.capabilities.RevisionChain == RevisionChainCurrentOnly && key != "" {
		replayed, replayErr := c.lookupWriteResult(ctx, key, semantic)
		if replayErr != nil {
			return nil, replayErr
		}
		if replayed != nil {
			return replayed, nil
		}
	}
	target, err := c.resolveWriteTarget(ctx, normalized)
	if err != nil {
		return nil, err
	}
	return c.applyRevision(ctx, target, revision, data, key, semantic)
}

// Edit replaces one exact text fragment. On the inline path it uses the
// single-round-trip `op_edit_text` kernel function.
func (c *Client) Edit(ctx context.Context, path, oldText, newText string, options WriteOptions) (*Node, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if oldText == "" {
		return nil, invalidInputError("edit pattern must not be empty", "edit_pattern")
	}
	if err := c.validateBase(options.BaseRevisionID); err != nil {
		return nil, err
	}
	if err := c.rejectCurrentOnlyBase(options.BaseRevisionID, "Edit"); err != nil {
		return nil, err
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return nil, err
	}
	if node.Kind != NodeKindFile {
		return nil, newError(
			"wrong_kind",
			normalized+" is not a file",
			stringPointer("edit only files"),
			&normalized,
			stringPointer("node_kind"),
			false,
		)
	}
	current, err := c.readCurrent(ctx, node.ID)
	if err != nil {
		return nil, err
	}
	if current.Content.Storage == StorageKindInline {
		semantic := ""
		if options.IdempotencyKey != "" {
			semantic, err = editFingerprint(normalized, oldText, newText, c.workspace)
			if err != nil {
				return nil, err
			}
			replay, replayErr := c.replayEdit(ctx, options.IdempotencyKey, semantic, normalized)
			if replayErr != nil {
				return nil, replayErr
			}
			if replay != nil {
				return replay, nil
			}
		}
		base := options.BaseRevisionID
		if base == nil && c.capabilities.RevisionChain == RevisionChainFull {
			base = node.CurrentRevisionID
		}
		contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, semantic))
		if err != nil {
			return nil, err
		}
		var result writeResultWire
		err = c.callJSON(
			ctx,
			"edit",
			"op_edit_text",
			"$1, $2, $3, $4, $5::jsonb, $6",
			[]any{node.ID, oldText, newText, nullableAny(base), contextJSON, c.limits.maxFileSize},
			&result,
		)
		if err != nil {
			return nil, err
		}
		return result.node(node), nil
	}
	content, err := c.materializeContent(ctx, current)
	if err != nil {
		return nil, err
	}
	text, err := decodeUTF8(content.Data, normalized)
	if err != nil {
		return nil, err
	}
	matches := countOccurrences(text, oldText)
	if matches == 0 {
		return nil, notFoundError(normalized)
	}
	if matches > 1 {
		return nil, newError(
			"conflict",
			fmt.Sprintf("pattern is not unique in %s (%d matches)", normalized, matches),
			stringPointer("include more surrounding context to disambiguate"),
			&normalized,
			stringPointer("edit_pattern"),
			false,
		)
	}
	updated := strings.Replace(text, oldText, newText, 1)
	base := options.BaseRevisionID
	if base == nil && current.Versioning == "versioned" {
		revisionID := current.ID
		base = &revisionID
	}
	writeOptions := WriteOptions{MimeType: content.MimeType, BaseRevisionID: base, IdempotencyKey: options.IdempotencyKey}
	return c.Write(ctx, normalized, []byte(updated), writeOptions)
}

// Mkdir creates a directory, optionally creating missing parents.
func (c *Client) Mkdir(ctx context.Context, path string, parents bool, options WriteOptions) (*Node, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if normalized == "/" {
		return nil, newError(
			"invalid_path",
			"the workspace root already exists implicitly",
			stringPointer("create a directory below `/`"),
			&normalized,
			stringPointer("workspace_path"),
			false,
		)
	}
	segments := strings.Split(normalized[1:], "/")
	var parentID *string
	currentPath := "/"
	var lastNode *Node
	for index, segment := range segments {
		currentPath = joinPath(currentPath, segment)
		isLast := index == len(segments)-1
		var existing *Node
		resolved, resolveErr := c.resolveNode(ctx, currentPath, false)
		if resolveErr != nil {
			var fsErr *Error
			if !errors.As(resolveErr, &fsErr) || fsErr.Code != "not_found" {
				return nil, resolveErr
			}
		} else {
			existing = resolved
		}
		if existing != nil {
			if existing.Kind != NodeKindDirectory {
				return nil, wrongKindError(currentPath + " exists and is not a directory")
			}
			if isLast && !parents {
				return nil, newError(
					"already_exists",
					currentPath+" already exists",
					stringPointer("pick another name, or use parents=true for idempotent mkdir"),
					&currentPath,
					stringPointer("sibling_name"),
					false,
				)
			}
			lastNode = existing
			parentID = &existing.ID
			continue
		}
		if !parents && !isLast {
			return nil, notFoundError(currentPath)
		}
		key := ""
		if isLast {
			key = options.IdempotencyKey
		}
		created, createErr := c.createNode(ctx, parentID, segment, "directory", nil, WriteOptions{IdempotencyKey: key}, "")
		if createErr != nil {
			return nil, createErr
		}
		lastNode = created
		parentID = &created.ID
	}
	if lastNode == nil {
		return nil, internalError("mkdir produced no node")
	}
	return lastNode, nil
}

// Move renames or relocates a node.
func (c *Client) Move(ctx context.Context, source, destination string, options WriteOptions) (*Node, error) {
	from, err := ValidateWorkspacePath(source)
	if err != nil {
		return nil, err
	}
	to, err := ValidateWorkspacePath(destination)
	if err != nil {
		return nil, err
	}
	if from == "/" || to == "/" {
		affected := from
		if affected != "/" {
			affected = to
		}
		return nil, newError(
			"invalid_path",
			"cannot move or replace the workspace root",
			stringPointer("move a node below the root"),
			&affected,
			stringPointer("workspace_path"),
			false,
		)
	}
	node, err := c.resolveNode(ctx, from, false)
	if err != nil {
		return nil, err
	}
	parent, err := c.resolveParentForWrite(ctx, to)
	if err != nil {
		return nil, err
	}
	if parent != nil && parent.Kind != NodeKindDirectory {
		return nil, wrongKindError(parentPath(to) + " is not a directory")
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return nil, err
	}
	var moved Node
	var parentArg any
	if parent != nil {
		parentArg = parent.ID
	}
	if err := c.callJSON(
		ctx,
		"move",
		"op_move_node",
		"$1, $2, $3, $4::jsonb",
		[]any{node.ID, parentArg, baseName(to), contextJSON},
		&moved,
	); err != nil {
		return nil, err
	}
	return &moved, nil
}

// Remove soft-deletes a node and returns the number of affected nodes.
func (c *Client) Remove(ctx context.Context, path string, recursive bool, options WriteOptions) (int64, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return 0, err
	}
	if normalized == "/" {
		return 0, newError(
			"invalid_path",
			"cannot delete the workspace root",
			stringPointer("delete a node below the root"),
			&normalized,
			stringPointer("workspace_path"),
			false,
		)
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return 0, err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return 0, err
	}
	value, err := c.call(ctx, "soft_delete", "op_soft_delete", "$1, $2, $3::jsonb", node.ID, recursive, contextJSON)
	if err != nil {
		return 0, err
	}
	affected, ok := anyInt64(value)
	if !ok {
		return 0, internalError("op_soft_delete returned a malformed count")
	}
	return affected, nil
}

// Restore restores a soft-deleted node.
func (c *Client) Restore(ctx context.Context, path string, options WriteOptions) error {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return err
	}
	node, err := c.resolveNode(ctx, normalized, true)
	if err != nil {
		return err
	}
	if node.DeletedAt == nil {
		return invalidInputError(normalized+" is not deleted; nothing to restore", "restore_target")
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return err
	}
	return c.callVoid(ctx, "restore", "op_restore", "$1, $2::jsonb", node.ID, contextJSON)
}

// Undo writes a new revision whose content equals an older revision.
func (c *Client) Undo(ctx context.Context, path, toRevisionID string, options WriteOptions) (*Revision, error) {
	if c.capabilities.RevisionChain == RevisionChainCurrentOnly {
		return nil, unsupportedError("revision_chain", "Undo is not available without a revision chain")
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	toRevision, err := ValidateUUID(toRevisionID, "to_revision_id")
	if err != nil {
		return nil, err
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return nil, err
	}
	if node.Kind != NodeKindFile {
		return nil, newError(
			"is_directory",
			normalized+" is a directory",
			stringPointer("undo applies to files only"),
			&normalized,
			stringPointer("node_kind"),
			false,
		)
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return nil, err
	}
	var revision Revision
	if err := c.callJSON(
		ctx,
		"undo_node",
		"op_undo_node",
		"$1, $2, $3::jsonb",
		[]any{node.ID, toRevision, contextJSON},
		&revision,
	); err != nil {
		return nil, err
	}
	return &revision, nil
}

// Savepoint captures a workspace undo watermark.
func (c *Client) Savepoint(ctx context.Context) (*Savepoint, error) {
	if c.capabilities.RevisionChain == RevisionChainCurrentOnly {
		return nil, unsupportedError("revision_chain", "Savepoint is not available without a revision chain")
	}
	filterJSON, err := marshalJSONString(map[string]any{"limit": 1})
	if err != nil {
		return nil, err
	}
	var entries []OpEntry
	if err := c.callJSON(ctx, "query_ops", "op_query_ops", "$1, $2::jsonb", []any{c.workspace, filterJSON}, &entries); err != nil {
		return nil, err
	}
	watermark := nilUUID
	if len(entries) > 0 && entries[0].LogID != "" {
		watermark = entries[0].LogID
	}
	return &Savepoint{Workspace: c.workspace, Watermark: watermark, CreatedAt: nowISO()}, nil
}

// UndoTo compensates every operation after a savepoint watermark.
func (c *Client) UndoTo(ctx context.Context, savepoint Savepoint, options UndoToOptions) (*UndoReport, error) {
	if c.capabilities.RevisionChain == RevisionChainCurrentOnly {
		return nil, unsupportedError("revision_chain", "UndoTo is not available without a revision chain")
	}
	if _, err := ValidateUUID(savepoint.Workspace, "savepoint_workspace"); err != nil {
		return nil, err
	}
	if _, err := ValidateUUID(savepoint.Watermark, "savepoint_watermark"); err != nil {
		return nil, err
	}
	if savepoint.Workspace != c.workspace {
		return nil, invalidInputError("savepoint belongs to a different workspace", "savepoint_workspace")
	}
	policy := options.OnConflict
	if policy == "" {
		policy = ConflictPolicySkip
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return nil, err
	}
	var report UndoReport
	if err := c.callJSON(
		ctx,
		"undo_to",
		"op_undo_to",
		"$1, $2, $3, $4::jsonb",
		[]any{c.workspace, savepoint.Watermark, string(policy), contextJSON},
		&report,
	); err != nil {
		return nil, err
	}
	return &report, nil
}

// ------------------------------------------------------------------
// Staging
// ------------------------------------------------------------------

// Stage opens a persisted staging session.
func (c *Client) Stage(ctx context.Context, ttlMs int64, idempotencyKey string) (*StagingSession, error) {
	if ttlMs <= 0 {
		return nil, invalidInputError("staging TTL must be a positive number of milliseconds", "staging_ttl")
	}
	ttlSecs := ttlMs / 1000
	ttlNanos := (ttlMs - ttlSecs*1000) * int64(time.Millisecond)
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, idempotencyKey, ""))
	if err != nil {
		return nil, err
	}
	var info StagingSessionInfo
	if err := c.callJSON(
		ctx,
		"begin_staging",
		"op_begin_staging",
		"$1, $2, $3, $4::jsonb",
		[]any{c.workspace, ttlSecs, int32(ttlNanos), contextJSON},
		&info,
	); err != nil {
		return nil, err
	}
	c.ownedStaging.Store(info.ID, struct{}{})
	return &StagingSession{client: c, info: info}, nil
}

// StagingSession is a persisted staging session scoped to the client that
// opened it.
type StagingSession struct {
	client *Client
	info   StagingSessionInfo
}

// ID returns the staging session identifier.
func (s *StagingSession) ID() string { return s.info.ID }

// ExpiresAt returns the session expiry timestamp.
func (s *StagingSession) ExpiresAt() string { return s.info.ExpiresAt }

// Snapshot returns the session snapshot captured by Stage.
func (s *StagingSession) Snapshot() StagingSessionInfo { return s.info }

// Info reloads the session snapshot after an ownership check.
func (s *StagingSession) Info(ctx context.Context) (*StagingSessionInfo, error) {
	return s.client.stagingInfo(ctx, s.info.ID)
}

// Write stages a whole-file write.
func (s *StagingSession) Write(ctx context.Context, path string, data []byte, options WriteOptions) (*StagedOpRecord, error) {
	return s.client.stagingWrite(ctx, s.info.ID, path, data, options)
}

// Edit stages a single exact text replacement.
func (s *StagingSession) Edit(ctx context.Context, path, oldText, newText string, options WriteOptions) (*StagedOpRecord, error) {
	return s.client.stagingEdit(ctx, s.info.ID, path, oldText, newText, options)
}

// Mkdir stages a directory creation.
func (s *StagingSession) Mkdir(ctx context.Context, path string, parents bool) (*StagedOpRecord, error) {
	return s.client.stagingMkdir(ctx, s.info.ID, path, parents)
}

// Move stages a move.
func (s *StagingSession) Move(ctx context.Context, source, destination string) (*StagedOpRecord, error) {
	return s.client.stagingMove(ctx, s.info.ID, source, destination)
}

// Remove stages a soft delete.
func (s *StagingSession) Remove(ctx context.Context, path string, recursive bool) (*StagedOpRecord, error) {
	return s.client.stagingRemove(ctx, s.info.ID, path, recursive)
}

// Restore stages a restore.
func (s *StagingSession) Restore(ctx context.Context, path string) (*StagedOpRecord, error) {
	return s.client.stagingRestore(ctx, s.info.ID, path)
}

// Commit applies every staged operation atomically.
func (s *StagingSession) Commit(ctx context.Context, options WriteOptions) (*StagedCommit, error) {
	result, err := s.client.stagingCommit(ctx, s.info.ID, options)
	if err != nil {
		return nil, err
	}
	s.client.ownedStaging.Delete(s.info.ID)
	return result, nil
}

// Abort discards the staging session.
func (s *StagingSession) Abort(ctx context.Context) error {
	if err := s.client.stagingAbort(ctx, s.info.ID); err != nil {
		return err
	}
	s.client.ownedStaging.Delete(s.info.ID)
	return nil
}

func (c *Client) stagingWrite(ctx context.Context, sessionID, path string, data []byte, options WriteOptions) (*StagedOpRecord, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if err := c.validateBase(options.BaseRevisionID); err != nil {
		return nil, err
	}
	if err := c.rejectCurrentOnlyBase(options.BaseRevisionID, "staged write"); err != nil {
		return nil, err
	}
	revision, err := c.prepareRevision(normalized, data, options)
	if err != nil {
		return nil, err
	}
	return c.appendStagedWrite(ctx, sessionID, normalized, revision, data)
}

func (c *Client) stagingEdit(ctx context.Context, sessionID, path, oldText, newText string, options WriteOptions) (*StagedOpRecord, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if oldText == "" {
		return nil, invalidInputError("edit pattern must not be empty", "edit_pattern")
	}
	if err := c.validateBase(options.BaseRevisionID); err != nil {
		return nil, err
	}
	if err := c.rejectCurrentOnlyBase(options.BaseRevisionID, "staged edit"); err != nil {
		return nil, err
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return nil, err
	}
	if node.Kind != NodeKindFile {
		return nil, wrongKindError(normalized + " is not a file")
	}
	content, err := c.readNode(ctx, node)
	if err != nil {
		return nil, err
	}
	text, err := decodeUTF8(content.Data, normalized)
	if err != nil {
		return nil, err
	}
	matches := countOccurrences(text, oldText)
	if matches == 0 {
		return nil, notFoundError(normalized)
	}
	if matches > 1 {
		return nil, newError(
			"conflict",
			fmt.Sprintf("pattern is not unique in %s (%d matches)", normalized, matches),
			stringPointer("include more surrounding context to disambiguate"),
			&normalized,
			stringPointer("edit_pattern"),
			false,
		)
	}
	updated := []byte(strings.Replace(text, oldText, newText, 1))
	base := options.BaseRevisionID
	if c.capabilities.RevisionChain == RevisionChainFull && base == nil {
		base = node.CurrentRevisionID
	}
	revision, err := c.prepareRevision(
		normalized,
		updated,
		WriteOptions{MimeType: content.MimeType, BaseRevisionID: base},
	)
	if err != nil {
		return nil, err
	}
	return c.appendStagedWrite(ctx, sessionID, normalized, revision, updated)
}

func (c *Client) stagingMkdir(ctx context.Context, sessionID, path string, parents bool) (*StagedOpRecord, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	return c.appendStaged(ctx, sessionID, StagedOperation{Op: "mkdir", Path: normalized, Parents: parents})
}

func (c *Client) stagingMove(ctx context.Context, sessionID, source, destination string) (*StagedOpRecord, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	from, err := ValidateWorkspacePath(source)
	if err != nil {
		return nil, err
	}
	to, err := ValidateWorkspacePath(destination)
	if err != nil {
		return nil, err
	}
	return c.appendStaged(ctx, sessionID, StagedOperation{Op: "move", Source: from, Destination: to})
}

func (c *Client) stagingRemove(ctx context.Context, sessionID, path string, recursive bool) (*StagedOpRecord, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	return c.appendStaged(ctx, sessionID, StagedOperation{Op: "delete", Path: normalized, Recursive: recursive})
}

func (c *Client) stagingRestore(ctx context.Context, sessionID, path string) (*StagedOpRecord, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	return c.appendStaged(ctx, sessionID, StagedOperation{Op: "restore", Path: normalized})
}

func (c *Client) stagingInfo(ctx context.Context, sessionID string) (*StagingSessionInfo, error) {
	return c.stagingInfoChecked(ctx, sessionID)
}

func (c *Client) stagingCommit(ctx context.Context, sessionID string, options WriteOptions) (*StagedCommit, error) {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return nil, err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return nil, err
	}
	var result StagedCommit
	if err := c.callJSON(
		ctx,
		"commit_staged",
		"op_commit_staged",
		"$1, $2::jsonb, $3",
		[]any{sessionID, contextJSON, c.limits.maxNodesPerWorkspace},
		&result,
	); err != nil {
		return nil, err
	}
	return &result, nil
}

func (c *Client) stagingAbort(ctx context.Context, sessionID string) error {
	if err := c.assertStagingOwned(ctx, sessionID); err != nil {
		return err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, "", ""))
	if err != nil {
		return err
	}
	return c.callVoid(ctx, "abort_staged", "op_abort_staged", "$1, $2, $3::jsonb", sessionID, nil, contextJSON)
}

func (c *Client) appendStaged(ctx context.Context, sessionID string, operation StagedOperation) (*StagedOpRecord, error) {
	opID, err := newUUIDv4()
	if err != nil {
		return nil, internalError("failed to allocate a staged operation id")
	}
	operationJSON, err := marshalJSONString(operation)
	if err != nil {
		return nil, err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, "", ""))
	if err != nil {
		return nil, err
	}
	var record StagedOpRecord
	if err := c.callJSON(
		ctx,
		"append_staged",
		"op_append_staged",
		"$1, $2, $3::jsonb, $4::jsonb",
		[]any{sessionID, opID, operationJSON, contextJSON},
		&record,
	); err != nil {
		return nil, err
	}
	return &record, nil
}

func (c *Client) appendStagedWrite(ctx context.Context, sessionID, path string, revision StagedRevision, data []byte) (*StagedOpRecord, error) {
	leaseID := ""
	if revision.Content.Storage == StorageKindExternal {
		allocated, err := c.putExternal(ctx, revision, data, stagingLease)
		if err != nil {
			return nil, err
		}
		leaseID = allocated
	}
	record, err := c.appendStaged(ctx, sessionID, StagedOperation{Op: "write", Path: path, Revision: &revision})
	if leaseID != "" {
		_ = c.releaseLease(ctx, leaseID)
	}
	return record, err
}

func (c *Client) assertStagingOwned(ctx context.Context, sessionID string) error {
	if _, owned := c.ownedStaging.Load(sessionID); owned {
		return nil
	}
	if _, err := c.stagingInfoChecked(ctx, sessionID); err != nil {
		return err
	}
	c.ownedStaging.Store(sessionID, struct{}{})
	return nil
}

func (c *Client) stagingInfoChecked(ctx context.Context, sessionID string) (*StagingSessionInfo, error) {
	identifier, err := ValidateUUID(sessionID, "staging_session_id")
	if err != nil {
		return nil, err
	}
	var info StagingSessionInfo
	if err := c.callJSON(ctx, "get_staging", "op_get_staging", "$1", []any{identifier}, &info); err != nil {
		return nil, err
	}
	if info.WorkspaceID != c.workspace {
		return nil, notFoundError("staging session " + sessionID)
	}
	return &info, nil
}

// ------------------------------------------------------------------
// Uploads, adopt, GC
// ------------------------------------------------------------------

// RequestUpload creates an upload request and returns a presigned PUT ticket.
func (c *Client) RequestUpload(ctx context.Context, path string, options UploadOptions) (*UploadTicket, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if err := c.rejectCurrentOnlyBase(options.BaseRevisionID, "RequestUpload"); err != nil {
		return nil, err
	}
	if !c.capabilities.Presign.Put {
		return nil, unsupportedError("presign_put", "this storage backend cannot presign PUT requests")
	}
	if options.TTLMs <= 0 {
		return nil, invalidInputError("upload TTL must be positive", "upload_ttl")
	}
	if options.ExpectedSize > c.limits.maxFileSize {
		return nil, newError(
			"quota_exceeded",
			fmt.Sprintf("expected upload size %d exceeds max_file_size", options.ExpectedSize),
			stringPointer("raise max_file_size or upload a smaller object"),
			&normalized,
			stringPointer("max_file_size"),
			false,
		)
	}
	uploadID, err := newUUIDv4()
	if err != nil {
		return nil, internalError("failed to allocate an upload id")
	}
	stagingKey := "staging/" + c.workspace + "/" + uploadID
	expiresAt := time.Now().UTC().Add(time.Duration(options.TTLMs) * time.Millisecond).Format(time.RFC3339Nano)
	payload := map[string]any{
		"id":               uploadID,
		"workspace_id":     c.workspace,
		"path":             normalized,
		"staging_key":      stagingKey,
		"expected_hash":    options.ExpectedSha256,
		"expected_size":    options.ExpectedSize,
		"mime_type":        options.MimeType,
		"base_revision_id": options.BaseRevisionID,
		"expires_at":       expiresAt,
	}
	payloadJSON, err := marshalJSONString(payload)
	if err != nil {
		return nil, err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		return nil, err
	}
	var request UploadRequest
	if err := c.callJSON(
		ctx,
		"create_upload",
		"op_create_upload",
		"$1::jsonb, $2::jsonb",
		[]any{payloadJSON, contextJSON},
		&request,
	); err != nil {
		return nil, err
	}
	ttlSec := (options.TTLMs + 999) / 1000
	if ttlSec < 1 {
		ttlSec = 1
	}
	url, err := c.storage.PresignPut(ctx, ManagedLocator(request.StagingKey), ttlSec, options.MimeType)
	if err != nil {
		return nil, err
	}
	return &UploadTicket{
		UploadID:  request.ID,
		URL:       url,
		Headers:   map[string]string{},
		ExpiresAt: request.ExpiresAt,
	}, nil
}

// FinalizeUpload verifies the staged object and commits it as file content.
func (c *Client) FinalizeUpload(ctx context.Context, uploadID string, options WriteOptions) (*Node, error) {
	identifier, err := ValidateUUID(uploadID, "upload_id")
	if err != nil {
		return nil, err
	}
	var request UploadRequest
	if err := c.callJSON(ctx, "get_upload", "op_get_upload", "$1", []any{identifier}, &request); err != nil {
		return nil, err
	}
	if request.WorkspaceID != c.workspace {
		return nil, notFoundError("upload request " + uploadID)
	}
	if request.Status == "committed" {
		if request.Result == nil {
			return nil, internalError("committed upload request has no persisted result")
		}
		if request.Result.CurrentOnlyResult != nil {
			return &request.Result.CurrentOnlyResult.Node, nil
		}
		return c.getNodeByID(ctx, request.Result.NodeID, false)
	}
	if request.Status == "aborted" {
		return nil, newError(
			"conflict",
			"upload request "+uploadID+" is aborted",
			stringPointer("request a fresh upload"),
			nil,
			stringPointer("upload_status"),
			false,
		)
	}
	expiresAt, parseErr := time.Parse(time.RFC3339Nano, request.ExpiresAt)
	if parseErr == nil && !expiresAt.After(time.Now().UTC()) {
		contextJSON, contextErr := marshalJSONString(makeOperationContext(c.actor, "", ""))
		if contextErr != nil {
			return nil, contextErr
		}
		_ = c.callVoid(ctx, "expire_upload", "op_abort_upload", "$1, $2, $3::jsonb", uploadID, nowISO(), contextJSON)
		return nil, newError(
			"conflict",
			"upload request "+uploadID+" has expired",
			stringPointer("request a fresh upload"),
			nil,
			stringPointer("upload_expiry"),
			false,
		)
	}
	stagingLocator := ManagedLocator(request.StagingKey)
	head, err := c.storage.Head(ctx, stagingLocator)
	if err != nil {
		return nil, err
	}
	if head.SizeBytes != request.ExpectedSize {
		return nil, newError(
			"conflict",
			fmt.Sprintf("uploaded object size %d does not match expected %d", head.SizeBytes, request.ExpectedSize),
			stringPointer("re-upload the complete object"),
			&request.Path,
			stringPointer("expected_size"),
			false,
		)
	}
	data, err := c.storage.Get(ctx, stagingLocator)
	if err != nil {
		return nil, err
	}
	if sha256Hex(data) != request.ExpectedHash {
		return nil, newError(
			"conflict",
			"uploaded object sha256 does not match the declared digest",
			stringPointer("re-upload the complete object"),
			&request.Path,
			stringPointer("expected_sha256"),
			false,
		)
	}
	contentKey := "content/" + request.ExpectedHash
	destination := ManagedLocator(contentKey)
	leaseID, err := newUUIDv4()
	if err != nil {
		return nil, internalError("failed to allocate an object lease id")
	}
	if err := c.acquireLease(ctx, leaseID, contentKey, time.Now().UTC().Add(objectLease)); err != nil {
		return nil, err
	}
	release := func() { _ = c.releaseLease(ctx, leaseID) }
	if err := c.storage.Copy(ctx, stagingLocator, destination); err != nil {
		release()
		return nil, err
	}
	key := contentKey
	revision := StagedRevision{
		BaseRevisionID:   request.BaseRevisionID,
		Content:          RevisionContent{Storage: StorageKindExternal, ContentKey: &key},
		ContentHash:      request.ExpectedHash,
		SizeBytes:        request.ExpectedSize,
		MimeType:         request.MimeType,
		IntegrityStatus:  IntegrityStatusVerified,
		ContentOwnership: ContentOwnershipManaged,
		Status:           "committed",
		Operation:        "write",
	}
	revisionJSON, err := marshalJSONString(revision)
	if err != nil {
		release()
		return nil, err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, ""))
	if err != nil {
		release()
		return nil, err
	}
	var result StoredUploadResult
	if err := c.callJSON(
		ctx,
		"commit_upload",
		"op_commit_upload",
		"$1, $2::jsonb, $3::jsonb",
		[]any{uploadID, revisionJSON, contextJSON},
		&result,
	); err != nil {
		release()
		return nil, err
	}
	release()
	_ = c.storage.Delete(ctx, stagingLocator)
	if result.CurrentOnlyResult != nil {
		return &result.CurrentOnlyResult.Node, nil
	}
	return c.getNodeByID(ctx, result.NodeID, false)
}

// ReadURL presigns a GET URL for external content.
func (c *Client) ReadURL(ctx context.Context, path string, ttlSec int64) (string, error) {
	if ttlSec <= 0 {
		return "", invalidInputError("ReadURL TTL must be a positive integer of seconds", "read_url_ttl")
	}
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return "", err
	}
	node, err := c.resolveNode(ctx, normalized, false)
	if err != nil {
		return "", err
	}
	if node.Kind != NodeKindFile {
		return "", newError(
			"is_directory",
			normalized+" is a directory",
			stringPointer("use ReadURL on files only"),
			&normalized,
			stringPointer("node_kind"),
			false,
		)
	}
	if !c.capabilities.Presign.Get {
		return "", unsupportedError("presign_get", "this storage backend cannot presign GET requests")
	}
	current, err := c.readCurrent(ctx, node.ID)
	if err != nil {
		return "", err
	}
	if current.Content.Storage == StorageKindInline {
		return "", invalidInputError(normalized+" is inline; use Read() instead of ReadURL()", "content_storage")
	}
	key := ""
	if current.Content.ContentKey != nil {
		key = *current.Content.ContentKey
	}
	return c.storage.PresignGet(ctx, locatorForContent(key, current.ContentOwnership), ttlSec)
}

// Adopt links a host-owned object into the workspace.
func (c *Client) Adopt(ctx context.Context, path, objectKey string, policy AdoptPolicy, options WriteOptions) (*Node, error) {
	normalized, err := ValidateWorkspacePath(path)
	if err != nil {
		return nil, err
	}
	if err := c.validateBase(options.BaseRevisionID); err != nil {
		return nil, err
	}
	if err := c.rejectCurrentOnlyBase(options.BaseRevisionID, "Adopt"); err != nil {
		return nil, err
	}
	key, err := ValidateAdoptedObjectKey(objectKey)
	if err != nil {
		return nil, err
	}
	borrowed := BorrowedLocator(key)
	head, err := c.storage.Head(ctx, borrowed)
	if err != nil {
		return nil, err
	}
	if head.SizeBytes > c.limits.maxFileSize {
		return nil, newError(
			"quota_exceeded",
			fmt.Sprintf("adopted object size %d exceeds max_file_size", head.SizeBytes),
			stringPointer("raise max_file_size or adopt a smaller object"),
			&normalized,
			stringPointer("max_file_size"),
			false,
		)
	}
	var hash string
	var integrity IntegrityStatus
	var size int64
	if policy.Mode == "verify" {
		data, err := c.storage.Get(ctx, borrowed)
		if err != nil {
			return nil, err
		}
		if int64(len(data)) != head.SizeBytes {
			return nil, newError(
				"conflict",
				"adopted object size changed during verification",
				stringPointer("retry the adopt"),
				&normalized,
				stringPointer("adopt_size"),
				true,
			)
		}
		hash = sha256Hex(data)
		integrity = IntegrityStatusVerified
		size = int64(len(data))
	} else {
		if head.SizeBytes != policy.SizeBytes {
			return nil, newError(
				"conflict",
				fmt.Sprintf("adopted object size %d does not match declared %d", head.SizeBytes, policy.SizeBytes),
				stringPointer("re-declare the object size"),
				&normalized,
				stringPointer("adopt_size"),
				false,
			)
		}
		hash = policy.SHA256
		integrity = IntegrityStatusDeclared
		size = head.SizeBytes
	}
	base := options.BaseRevisionID
	mime := options.MimeType
	if mime == "" {
		mime = guessMime(normalized)
	}
	revision := StagedRevision{
		BaseRevisionID:   base,
		Content:          RevisionContent{Storage: StorageKindExternal, ContentKey: &key},
		ContentHash:      hash,
		SizeBytes:        size,
		MimeType:         mime,
		IntegrityStatus:  integrity,
		ContentOwnership: ContentOwnershipBorrowed,
		Status:           "committed",
		Operation:        "write",
	}
	semantic := ""
	if options.IdempotencyKey != "" {
		semantic, err = writeAtPathFingerprint(normalized, revision, c.workspace)
		if err != nil {
			return nil, err
		}
	}
	if c.capabilities.RevisionChain == RevisionChainCurrentOnly && options.IdempotencyKey != "" {
		replayed, replayErr := c.lookupWriteResult(ctx, options.IdempotencyKey, semantic)
		if replayErr != nil {
			return nil, replayErr
		}
		if replayed != nil {
			return replayed, nil
		}
	}
	target, err := c.resolveWriteTarget(ctx, normalized)
	if err != nil {
		return nil, err
	}
	return c.applyRevision(ctx, target, revision, nil, options.IdempotencyKey, semantic)
}

// GCOrphans deletes unreferenced managed objects past a grace period.
func (c *Client) GCOrphans(ctx context.Context, options GcOptions) (*GcReport, error) {
	if !c.storage.Capabilities().List {
		return nil, unsupportedError("gc_orphans", "this storage backend cannot list objects")
	}
	if options.GracePeriodMs < 0 {
		return nil, invalidInputError("GC grace period must be non-negative", "orphan_grace")
	}
	batchSize, err := positiveLimit(options.BatchSize, "gc_batch_size")
	if err != nil {
		return nil, err
	}
	if batchSize > maxReferenceKeyBatch {
		batchSize = maxReferenceKeyBatch
	}
	cutoff := time.Now().UTC().Add(-time.Duration(options.GracePeriodMs) * time.Millisecond)
	now := nowISO()
	report := &GcReport{
		DeletedKeys:     make([]string, 0),
		WouldDeleteKeys: make([]string, 0),
		Failures:        make([]GcFailure, 0),
	}
	pending := make([]string, 0, batchSize)

	flush := func() error {
		if len(pending) == 0 {
			return nil
		}
		keys := append([]string(nil), pending...)
		pending = pending[:0]
		live, err := c.referencedObjectKeys(ctx, keys, now)
		if err != nil {
			return err
		}
		protected := make(map[string]struct{}, len(live))
		for _, key := range live {
			protected[key] = struct{}{}
		}
		for _, key := range keys {
			if _, ok := protected[key]; ok {
				report.ProtectedObjects++
				continue
			}
			if options.DryRun {
				report.WouldDeleteKeys = append(report.WouldDeleteKeys, key)
				continue
			}
			if deleteErr := c.storage.Delete(ctx, ManagedLocator(key)); deleteErr != nil {
				report.Failures = append(report.Failures, GcFailure{Key: key, Error: deleteErr})
				continue
			}
			report.DeletedKeys = append(report.DeletedKeys, key)
		}
		return nil
	}

	for _, prefix := range []string{"content/", "staging/"} {
		objects, err := c.storage.List(ctx, prefix)
		if err != nil {
			return nil, err
		}
		for _, object := range objects {
			if !strings.HasPrefix(object.Key, prefix) {
				return nil, newError(
					"backend",
					"storage listing for "+prefix+" returned an out-of-prefix key",
					nil,
					nil,
					stringPointer("storage_listing"),
					false,
				)
			}
			report.ScannedObjects++
			if !object.LastModified.After(cutoff) {
				report.EligibleObjects++
				pending = append(pending, object.Key)
				if int64(len(pending)) >= batchSize {
					if err := flush(); err != nil {
						return nil, err
					}
				}
			}
		}
	}
	if err := flush(); err != nil {
		return nil, err
	}
	return report, nil
}

func (c *Client) referencedObjectKeys(ctx context.Context, keys []string, now string) ([]string, error) {
	sql := fmt.Sprintf(
		"SELECT pg_catalog.to_jsonb(%s.%s($1::text[], $2)) AS result",
		c.schemaQuoted,
		mustQuoteIdent("op_referenced_object_keys"),
	)
	value, err := c.run(ctx, "referenced_object_keys", sql, pgTextArrayLiteral(keys), now)
	if err != nil {
		return nil, err
	}
	var live []string
	if value == nil {
		return live, nil
	}
	if err := decodeJSON(value, &live); err != nil {
		return nil, internalError("op_referenced_object_keys returned malformed JSON")
	}
	return live, nil
}

// ------------------------------------------------------------------
// Internals
// ------------------------------------------------------------------

func (c *Client) handshake(ctx context.Context) (Capabilities, error) {
	sql := fmt.Sprintf("SELECT %s.%s() AS result", c.schemaQuoted, mustQuoteIdent("capabilities"))
	value, err := runInSavepoint(ctx, c.executor, c.counter, func() (any, error) {
		return c.executor.QueryValue(ctx, sql)
	})
	if err != nil {
		return Capabilities{}, MapKernelProbeError("capabilities", err)
	}
	if value == nil {
		return Capabilities{}, internalError("capabilities() returned a malformed JSON snapshot")
	}
	var snapshot map[string]any
	if err := decodeJSON(value, &snapshot); err != nil || snapshot == nil {
		return Capabilities{}, internalError("capabilities() returned a malformed JSON snapshot")
	}
	contractVersion, ok := anyInt64(snapshot["kernel_contract_version"])
	if !ok || contractVersion != 1 {
		return Capabilities{}, newError(
			"schema_version_too_old",
			fmt.Sprintf(
				"PostgreSQL kernel contract version %v is not supported (expected 1)",
				snapshot["kernel_contract_version"],
			),
			stringPointer("run `holtfs migrate up` with a matching runtime"),
			nil,
			stringPointer("pg_kernel"),
			false,
		)
	}
	revisionChain, _ := snapshot["revision_chain"].(string)
	if revisionChain != "full" && revisionChain != "current_only" {
		return Capabilities{}, internalError("capabilities() returned an unknown revision_chain")
	}
	layoutMode, _ := snapshot["layout_mode"].(string)
	if layoutMode != "managed" && layoutMode != "bound" {
		return Capabilities{}, internalError("capabilities() returned an unknown layout_mode")
	}
	presign := c.storage.Capabilities()
	kernelVersion, _ := snapshot["kernel_version"].(string)
	layoutFingerprint, _ := snapshot["layout_fingerprint"].(string)
	layoutContractVersion, _ := anyInt64(snapshot["layout_contract_version"])
	schemaVersion, _ := anyInt64(snapshot["schema_version"])
	return Capabilities{
		RevisionChain:         RevisionChain(revisionChain),
		Presign:               PresignCapabilities{Get: presign.PresignGet, Put: presign.PresignPut},
		KernelVersion:         kernelVersion,
		KernelContractVersion: 1,
		LayoutMode:            layoutMode,
		LayoutContractVersion: layoutContractVersion,
		LayoutFingerprint:     layoutFingerprint,
		SchemaVersion:         schemaVersion,
	}, nil
}

func (c *Client) run(ctx context.Context, op, sql string, args ...any) (any, error) {
	value, err := runInSavepoint(ctx, c.executor, c.counter, func() (any, error) {
		return c.executor.QueryValue(ctx, sql, args...)
	})
	if err != nil {
		return nil, MapPgError(op, err)
	}
	return value, nil
}

func (c *Client) call(ctx context.Context, op, fn, placeholders string, args ...any) (any, error) {
	sql := fmt.Sprintf("SELECT %s.%s(%s) AS result", c.schemaQuoted, mustQuoteIdent(fn), placeholders)
	return c.run(ctx, op, sql, args...)
}

// callVoid invokes a kernel function that RETURNS void. PostgreSQL reports
// those as the `void` pseudo-type, which pgx cannot scan into `any`, so the
// statement is executed rather than queried.
func (c *Client) callVoid(ctx context.Context, op, fn, placeholders string, args ...any) error {
	sql := fmt.Sprintf("SELECT %s.%s(%s)", c.schemaQuoted, mustQuoteIdent(fn), placeholders)
	_, err := runInSavepoint(ctx, c.executor, c.counter, func() (struct{}, error) {
		return struct{}{}, c.executor.Exec(ctx, sql, args...)
	})
	if err != nil {
		return MapPgError(op, err)
	}
	return nil
}

func (c *Client) callJSON(ctx context.Context, op, fn, placeholders string, args []any, target any) error {
	value, err := c.call(ctx, op, fn, placeholders, args...)
	if err != nil {
		return err
	}
	if value == nil {
		return internalError(fn + " returned no row")
	}
	if err := decodeJSON(value, target); err != nil {
		return internalError(fn + " returned malformed JSON")
	}
	return nil
}

func (c *Client) resolveNode(ctx context.Context, path string, includeDeleted bool) (*Node, error) {
	var node Node
	if err := c.callJSON(
		ctx,
		"resolve_path",
		"op_resolve_path",
		"$1, $2, $3",
		[]any{c.workspace, path, includeDeleted},
		&node,
	); err != nil {
		return nil, err
	}
	return &node, nil
}

func (c *Client) getNodeByID(ctx context.Context, nodeID string, includeDeleted bool) (*Node, error) {
	var node Node
	if err := c.callJSON(
		ctx,
		"get_node",
		"op_get_node",
		"$1, $2, $3",
		[]any{c.workspace, nodeID, includeDeleted},
		&node,
	); err != nil {
		return nil, err
	}
	return &node, nil
}

func (c *Client) assertNodeInWorkspace(ctx context.Context, nodeID string) error {
	if _, err := c.getNodeByID(ctx, nodeID, true); err != nil {
		var fsErr *Error
		if errors.As(err, &fsErr) && fsErr.Code == "not_found" {
			return notFoundError("node " + nodeID)
		}
		return err
	}
	return nil
}

func (c *Client) readCurrent(ctx context.Context, nodeID string) (*CurrentContent, error) {
	var current CurrentContent
	if err := c.callJSON(ctx, "read_current", "op_read_current", "$1", []any{nodeID}, &current); err != nil {
		return nil, err
	}
	return &current, nil
}

func (c *Client) prepareRevision(path string, data []byte, options WriteOptions) (StagedRevision, error) {
	if int64(len(data)) > c.limits.maxFileSize {
		return StagedRevision{}, newError(
			"quota_exceeded",
			fmt.Sprintf(
				"content size %d exceeds the %d-byte max_file_size limit",
				len(data),
				c.limits.maxFileSize,
			),
			stringPointer("raise max_file_size or write a smaller file"),
			&path,
			stringPointer("max_file_size"),
			false,
		)
	}
	mime := options.MimeType
	if mime == "" {
		mime = guessMime(path)
	}
	hash := sha256Hex(data)
	var content RevisionContent
	if isTextMime(mime) && int64(len(data)) <= c.inlineThreshold {
		text, err := decodeUTF8(data, path)
		if err != nil {
			return StagedRevision{}, err
		}
		content = RevisionContent{Storage: StorageKindInline, Text: &text}
	} else {
		key := "content/" + hash
		content = RevisionContent{Storage: StorageKindExternal, ContentKey: &key}
	}
	return StagedRevision{
		BaseRevisionID:   options.BaseRevisionID,
		Content:          content,
		ContentHash:      hash,
		SizeBytes:        int64(len(data)),
		MimeType:         mime,
		IntegrityStatus:  IntegrityStatusVerified,
		ContentOwnership: ContentOwnershipManaged,
		Status:           "committed",
		Operation:        "write",
	}, nil
}

func (c *Client) resolveWriteTarget(ctx context.Context, path string) (*writeTarget, error) {
	node, err := c.resolveNode(ctx, path, false)
	if err == nil {
		if node.Kind != NodeKindFile {
			return nil, wrongKindError(path + " is a directory")
		}
		return &writeTarget{existing: node}, nil
	}
	var fsErr *Error
	if !errors.As(err, &fsErr) || fsErr.Code != "not_found" {
		return nil, err
	}
	parent, err := c.resolveParentForWrite(ctx, path)
	if err != nil {
		return nil, err
	}
	if parent != nil && parent.Kind != NodeKindDirectory {
		return nil, wrongKindError(parentPath(path) + " is not a directory")
	}
	target := &writeTarget{name: baseName(path)}
	if parent != nil {
		target.parentID = &parent.ID
	}
	return target, nil
}

func (c *Client) resolveParentForWrite(ctx context.Context, path string) (*Node, error) {
	parent := parentPath(path)
	if parent == "/" {
		return nil, nil
	}
	return c.resolveNode(ctx, parent, false)
}

func (c *Client) applyRevision(
	ctx context.Context,
	target *writeTarget,
	revision StagedRevision,
	data []byte,
	idempotencyKey, semanticFingerprint string,
) (*Node, error) {
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, idempotencyKey, semanticFingerprint))
	if err != nil {
		return nil, err
	}
	leaseID := ""
	if revision.Content.Storage == StorageKindExternal && data != nil {
		allocated, putErr := c.putExternal(ctx, revision, data, objectLease)
		if putErr != nil {
			return nil, putErr
		}
		leaseID = allocated
	}
	if leaseID != "" {
		defer func() { _ = c.releaseLease(ctx, leaseID) }()
	}
	if target.existing == nil {
		created := revision
		created.BaseRevisionID = nil
		return c.createNode(
			ctx,
			target.parentID,
			target.name,
			"file",
			&created,
			WriteOptions{IdempotencyKey: idempotencyKey},
			semanticFingerprint,
		)
	}
	revisionJSON, err := marshalJSONString(revision)
	if err != nil {
		return nil, err
	}
	var result writeResultWire
	if err := c.callJSON(
		ctx,
		"write_content",
		"op_write_content",
		"$1, $2::jsonb, $3::jsonb",
		[]any{target.existing.ID, revisionJSON, contextJSON},
		&result,
	); err != nil {
		return nil, err
	}
	return result.node(target.existing), nil
}

func (c *Client) createNode(
	ctx context.Context,
	parentID *string,
	name, kind string,
	revision *StagedRevision,
	options WriteOptions,
	semanticFingerprint string,
) (*Node, error) {
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, options.IdempotencyKey, semanticFingerprint))
	if err != nil {
		return nil, err
	}
	var revisionJSON any
	if revision != nil {
		revisionJSON, err = marshalJSONString(*revision)
		if err != nil {
			return nil, err
		}
	}
	var parent any
	if parentID != nil {
		parent = *parentID
	}
	var node Node
	if err := c.callJSON(
		ctx,
		"create_node",
		"op_create_node",
		"$1, $2, $3, $4, $5::jsonb, $6::jsonb, $7",
		[]any{c.workspace, parent, name, kind, revisionJSON, contextJSON, c.limits.maxNodesPerWorkspace},
		&node,
	); err != nil {
		return nil, err
	}
	return &node, nil
}

func (c *Client) putExternal(ctx context.Context, revision StagedRevision, data []byte, leaseTTL time.Duration) (string, error) {
	if revision.Content.Storage != StorageKindExternal || revision.Content.ContentKey == nil {
		return "", internalError("expected external content")
	}
	contentKey := *revision.Content.ContentKey
	leaseID, err := newUUIDv4()
	if err != nil {
		return "", internalError("failed to allocate an object lease id")
	}
	if err := c.acquireLease(ctx, leaseID, contentKey, time.Now().UTC().Add(leaseTTL)); err != nil {
		return "", err
	}
	if err := c.storage.Put(ctx, ManagedLocator(contentKey), data, revision.MimeType); err != nil {
		_ = c.releaseLease(ctx, leaseID)
		return "", err
	}
	return leaseID, nil
}

func (c *Client) acquireLease(ctx context.Context, leaseID, contentKey string, expiresAt time.Time) error {
	payload := map[string]any{
		"id":           leaseID,
		"workspace_id": c.workspace,
		"content_key":  contentKey,
		"expires_at":   expiresAt.Format(time.RFC3339Nano),
		"created_at":   nowISO(),
	}
	payloadJSON, err := marshalJSONString(payload)
	if err != nil {
		return err
	}
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, "", ""))
	if err != nil {
		return err
	}
	return c.callVoid(ctx, "acquire_lease", "op_acquire_lease", "$1::jsonb, $2::jsonb", payloadJSON, contextJSON)
}

func (c *Client) releaseLease(ctx context.Context, leaseID string) error {
	contextJSON, err := marshalJSONString(makeOperationContext(c.actor, "", ""))
	if err != nil {
		return err
	}
	return c.callVoid(ctx, "release_lease", "op_release_lease", "$1, $2::jsonb", leaseID, contextJSON)
}

func (c *Client) replayEdit(ctx context.Context, idempotencyKey, fingerprint, path string) (*Node, error) {
	filterJSON, err := marshalJSONString(map[string]any{"idempotency_key": idempotencyKey, "limit": 1})
	if err != nil {
		return nil, err
	}
	var entries []OpEntry
	if err := c.callJSON(ctx, "query_ops", "op_query_ops", "$1, $2::jsonb", []any{c.workspace, filterJSON}, &entries); err != nil {
		return nil, err
	}
	if len(entries) == 0 {
		return nil, nil
	}
	stored, ok := detailString(entries[0].Detail, "request_fingerprint")
	if !ok || stored != fingerprint {
		return nil, newError(
			"idempotency_conflict",
			"idempotency key reused with a different edit request",
			stringPointer("use a fresh idempotency key, or replay the exact same edit"),
			&path,
			stringPointer("idempotency_key"),
			false,
		)
	}
	if node, ok := detailNode(entries[0].Detail); ok {
		return &node, nil
	}
	return c.resolveNode(ctx, path, false)
}

func (c *Client) lookupWriteResult(ctx context.Context, key, fingerprint string) (*Node, error) {
	value, err := c.call(
		ctx,
		"lookup_write_result",
		"op_lookup_write_result",
		"$1, $2, $3",
		c.workspace,
		key,
		fingerprint,
	)
	if err != nil {
		return nil, err
	}
	if value == nil {
		return nil, nil
	}
	var node Node
	if err := decodeJSON(value, &node); err != nil {
		return nil, internalError("op_lookup_write_result returned malformed JSON")
	}
	return &node, nil
}

func (c *Client) validateBase(base *string) error {
	if base == nil {
		return nil
	}
	_, err := ValidateUUID(*base, "base_revision_id")
	return err
}

func (c *Client) rejectCurrentOnlyBase(base *string, operation string) error {
	if base != nil && c.capabilities.RevisionChain == RevisionChainCurrentOnly {
		return unsupportedError(
			"revision_base",
			operation+" with BaseRevisionID is not available on current_only layouts",
		)
	}
	return nil
}

func placeholderCapabilities(storage StorageBackend) Capabilities {
	presign := storage.Capabilities()
	return Capabilities{
		RevisionChain: RevisionChainFull,
		Presign:       PresignCapabilities{Get: presign.PresignGet, Put: presign.PresignPut},
		LayoutMode:    "managed",
	}
}

func resolveLimits(options Limits) resolvedLimits {
	limits := resolvedLimits{
		maxFileSize:          256 * 1024 * 1024,
		maxNodesPerWorkspace: 1_000_000,
		maxFindResults:       10_000,
		maxGrepResults:       10_000,
		maxOutputBytes:       16 * 1024 * 1024,
	}
	if options.MaxFileSize > 0 {
		limits.maxFileSize = options.MaxFileSize
	}
	if options.MaxNodesPerWorkspace > 0 {
		limits.maxNodesPerWorkspace = options.MaxNodesPerWorkspace
	}
	if options.MaxFindResults > 0 {
		limits.maxFindResults = options.MaxFindResults
	}
	if options.MaxGrepResults > 0 {
		limits.maxGrepResults = options.MaxGrepResults
	}
	if options.MaxOutputBytes > 0 {
		limits.maxOutputBytes = options.MaxOutputBytes
	}
	return limits
}

func nullableAny(value *string) any {
	if value == nil {
		return nil
	}
	return *value
}

// mustQuoteIdent quotes a compile-time kernel function name. The accepted
// grammar is validated first; a malformed constant is a programming error that
// surfaces as a structured internal error instead of an identifier injection.
func mustQuoteIdent(ident string) string {
	quoted, err := QuotePgIdent(ident)
	if err != nil {
		return `"invalid_identifier"`
	}
	return quoted
}
