//go:build linux && amd64 && cgo

package holtfs

import (
	"context"
	"encoding/json"
	"fmt"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

// UndoOptions controls one UndoTo batch (spec 0013).
type UndoOptions struct {
	// IdempotencyKey makes the batch replayable: a retry returns the first report.
	IdempotencyKey string
	// OnConflict selects skip (default) or abort semantics for drifted nodes.
	OnConflict ConflictPolicy
}

// Savepoint reads the current op-log watermark as a serializable token. The server stores
// nothing; the token may be persisted and reused across processes.
func (client *Client) Savepoint(ctx context.Context) (Savepoint, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Savepoint(operationID)
	})
	if err != nil {
		return Savepoint{}, err
	}
	return decodeJSONOutcome[Savepoint](outcome)
}

// UndoTo forward-compensates every write after the savepoint watermark. History is only
// ever appended: each compensation is a new op, never a rewrite. The report is exact —
// Completed is false whenever any conflict was skipped or the batch was aborted.
func (client *Client) UndoTo(
	ctx context.Context,
	savepoint Savepoint,
	options UndoOptions,
) (UndoReport, error) {
	switch options.OnConflict {
	case "", ConflictSkip, ConflictAbort:
	default:
		return UndoReport{}, configError("conflict policy must be skip or abort", "on_conflict")
	}
	token, err := json.Marshal(savepoint)
	if err != nil {
		return UndoReport{}, internalError(fmt.Sprintf("encode savepoint token: %v", err))
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.UndoTo(operationID, string(token), bindings.FfiUndoOptions{
			IdempotencyKey: optionalString(options.IdempotencyKey),
			OnConflict:     optionalString(string(options.OnConflict)),
		})
	})
	if err != nil {
		return UndoReport{}, err
	}
	return decodeJSONOutcome[UndoReport](outcome)
}
