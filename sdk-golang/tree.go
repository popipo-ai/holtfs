//go:build linux && amd64 && cgo

package holtfs

import (
	"context"
	"time"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

// ReadURL returns a short-lived presigned URL for external content.
func (client *Client) ReadURL(ctx context.Context, path string, ttl time.Duration) (string, error) {
	ttlNanos, err := positiveDurationNanos(ttl, "read_url_ttl")
	if err != nil {
		return "", err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiStringOutcome {
		return client.bridge.ReadUrl(operationID, path, ttlNanos)
	})
	if err != nil {
		return "", err
	}
	if err := bindingError(outcome.Error); err != nil {
		return "", err
	}
	return outcome.Value, nil
}

// Edit replaces one unambiguous occurrence in a UTF-8 file.
func (client *Client) Edit(
	ctx context.Context,
	path string,
	old string,
	new string,
	options WriteOptions,
) (Node, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Edit(operationID, path, old, new, bindingWriteOptions(options))
	})
	if err != nil {
		return Node{}, err
	}
	return decodeJSONOutcome[Node](outcome)
}

// Move renames or relocates one node and its subtree.
func (client *Client) Move(ctx context.Context, source string, destination string) (Node, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.MovePath(operationID, source, destination)
	})
	if err != nil {
		return Node{}, err
	}
	return decodeJSONOutcome[Node](outcome)
}

// Remove soft-deletes a node and returns the affected node count.
func (client *Client) Remove(ctx context.Context, path string, recursive bool) (uint64, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiU64Outcome {
		return client.bridge.Remove(operationID, path, recursive)
	})
	if err != nil {
		return 0, err
	}
	if err := bindingError(outcome.Error); err != nil {
		return 0, err
	}
	return outcome.Value, nil
}

// Restore makes a soft-deleted node visible again.
func (client *Client) Restore(ctx context.Context, path string) error {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiVoidOutcome {
		return client.bridge.Restore(operationID, path)
	})
	if err != nil {
		return err
	}
	return bindingError(outcome.Error)
}

// List returns direct, visible children without loading file contents.
func (client *Client) List(ctx context.Context, path string) ([]NodeEntry, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.List(operationID, path)
	})
	if err != nil {
		return nil, err
	}
	return decodeJSONOutcome[[]NodeEntry](outcome)
}

// Find recursively matches node basenames with a bounded glob query.
func (client *Client) Find(ctx context.Context, path string, glob string) ([]NodeEntry, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Find(operationID, path, glob)
	})
	if err != nil {
		return nil, err
	}
	return decodeJSONOutcome[[]NodeEntry](outcome)
}

// Grep searches inline UTF-8 content using literal substring semantics.
func (client *Client) Grep(
	ctx context.Context,
	path string,
	pattern string,
	ignoreCase bool,
) ([]GrepHit, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Grep(operationID, path, pattern, ignoreCase)
	})
	if err != nil {
		return nil, err
	}
	return decodeJSONOutcome[[]GrepHit](outcome)
}

// Stat returns node and current revision metadata without content bytes.
func (client *Client) Stat(ctx context.Context, path string) (NodeStat, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Stat(operationID, path)
	})
	if err != nil {
		return NodeStat{}, err
	}
	return decodeJSONOutcome[NodeStat](outcome)
}

// Log returns the newest append-only audit entries, optionally filtered by path.
func (client *Client) Log(ctx context.Context, path string, last uint32) ([]OpEntry, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Log(operationID, optionalString(path), last)
	})
	if err != nil {
		return nil, err
	}
	return decodeJSONOutcome[[]OpEntry](outcome)
}

// Undo appends a new committed revision that points to historical content.
func (client *Client) Undo(ctx context.Context, path string, revisionID string) (Revision, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Undo(operationID, path, revisionID)
	})
	if err != nil {
		return Revision{}, err
	}
	return decodeJSONOutcome[Revision](outcome)
}
