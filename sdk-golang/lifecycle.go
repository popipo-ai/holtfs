//go:build linux && amd64 && cgo

package holtfs

import (
	"context"
	"time"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

// StagingSession is a persisted, multi-operation write set owned by one Client.
type StagingSession struct {
	client *Client
	id     string
}

// ID returns the persisted session identifier.
func (session *StagingSession) ID() string {
	if session == nil {
		return ""
	}
	return session.id
}

// Stage creates a persistent multi-operation session.
func (client *Client) Stage(
	ctx context.Context,
	ttl time.Duration,
	idempotencyKey string,
) (*StagingSession, StagingSessionInfo, error) {
	ttlNanos, err := positiveDurationNanos(ttl, "staging_ttl")
	if err != nil {
		return nil, StagingSessionInfo{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Stage(operationID, ttlNanos, optionalString(idempotencyKey))
	})
	if err != nil {
		return nil, StagingSessionInfo{}, err
	}
	info, err := decodeJSONOutcome[StagingSessionInfo](outcome)
	if err != nil {
		return nil, StagingSessionInfo{}, err
	}
	return &StagingSession{client: client, id: info.ID}, info, nil
}

// Info reads the current persisted staging state.
func (session *StagingSession) Info(ctx context.Context) (StagingSessionInfo, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagingSessionInfo{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingInfo(operationID, sessionID)
	})
	if err != nil {
		return StagingSessionInfo{}, err
	}
	return decodeJSONOutcome[StagingSessionInfo](outcome)
}

// Write stages a whole-file create or replacement.
func (session *StagingSession) Write(
	ctx context.Context,
	path string,
	content []byte,
	options WriteOptions,
) (StagedOpRecord, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedOpRecord{}, err
	}
	owned := append([]byte(nil), content...)
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingWrite(
			operationID,
			sessionID,
			path,
			owned,
			bindingWriteOptions(options),
		)
	})
	if err != nil {
		return StagedOpRecord{}, err
	}
	return decodeJSONOutcome[StagedOpRecord](outcome)
}

// Edit stages one unambiguous UTF-8 replacement.
func (session *StagingSession) Edit(
	ctx context.Context,
	path string,
	old string,
	new string,
	options WriteOptions,
) (StagedOpRecord, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedOpRecord{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingEdit(
			operationID,
			sessionID,
			path,
			old,
			new,
			bindingWriteOptions(options),
		)
	})
	if err != nil {
		return StagedOpRecord{}, err
	}
	return decodeJSONOutcome[StagedOpRecord](outcome)
}

// Mkdir stages a directory creation.
func (session *StagingSession) Mkdir(
	ctx context.Context,
	path string,
	parents bool,
) (StagedOpRecord, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedOpRecord{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingMkdir(operationID, sessionID, path, parents)
	})
	if err != nil {
		return StagedOpRecord{}, err
	}
	return decodeJSONOutcome[StagedOpRecord](outcome)
}

// Move stages a rename or relocation.
func (session *StagingSession) Move(
	ctx context.Context,
	source string,
	destination string,
) (StagedOpRecord, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedOpRecord{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingMove(operationID, sessionID, source, destination)
	})
	if err != nil {
		return StagedOpRecord{}, err
	}
	return decodeJSONOutcome[StagedOpRecord](outcome)
}

// Remove stages a soft delete.
func (session *StagingSession) Remove(
	ctx context.Context,
	path string,
	recursive bool,
) (StagedOpRecord, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedOpRecord{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingRemove(operationID, sessionID, path, recursive)
	})
	if err != nil {
		return StagedOpRecord{}, err
	}
	return decodeJSONOutcome[StagedOpRecord](outcome)
}

// Restore stages restoration of a tombstoned node.
func (session *StagingSession) Restore(ctx context.Context, path string) (StagedOpRecord, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedOpRecord{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingRestore(operationID, sessionID, path)
	})
	if err != nil {
		return StagedOpRecord{}, err
	}
	return decodeJSONOutcome[StagedOpRecord](outcome)
}

// Commit atomically publishes all staged operations in ordinal order.
func (session *StagingSession) Commit(ctx context.Context) (StagedCommit, error) {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return StagedCommit{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.StagingCommit(operationID, sessionID)
	})
	if err != nil {
		return StagedCommit{}, err
	}
	return decodeJSONOutcome[StagedCommit](outcome)
}

// Abort makes an open staging session terminal without changing the visible tree.
func (session *StagingSession) Abort(ctx context.Context) error {
	client, sessionID, err := session.operationTarget()
	if err != nil {
		return err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiVoidOutcome {
		return client.bridge.StagingAbort(operationID, sessionID)
	})
	if err != nil {
		return err
	}
	return bindingError(outcome.Error)
}

func (session *StagingSession) operationTarget() (*Client, string, error) {
	if session == nil || session.client == nil || session.id == "" {
		return nil, "", ErrClosed
	}
	return session.client, session.id, nil
}

// UploadOptions describes one direct-to-storage upload request.
type UploadOptions struct {
	ExpectedSHA256 string
	ExpectedSize   uint64
	MimeType       string
	TTL            time.Duration
	Write          WriteOptions
}

// RequestUpload persists an upload request and returns its presigned PUT authorization.
func (client *Client) RequestUpload(
	ctx context.Context,
	path string,
	options UploadOptions,
) (UploadTicket, error) {
	ttlNanos, err := positiveDurationNanos(options.TTL, "upload_ttl")
	if err != nil {
		return UploadTicket{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.RequestUpload(
			operationID,
			path,
			options.ExpectedSHA256,
			options.ExpectedSize,
			options.MimeType,
			ttlNanos,
			bindingWriteOptions(options.Write),
		)
	})
	if err != nil {
		return UploadTicket{}, err
	}
	return decodeJSONOutcome[UploadTicket](outcome)
}

// FinalizeUpload verifies uploaded bytes and atomically commits the file revision.
func (client *Client) FinalizeUpload(ctx context.Context, uploadID string) (Node, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.FinalizeUpload(operationID, uploadID)
	})
	if err != nil {
		return Node{}, err
	}
	return decodeJSONOutcome[Node](outcome)
}

// AdoptPolicy is an immutable, validated-shape description of external object verification.
type AdoptPolicy struct {
	mode   string
	sha256 string
	size   uint64
}

// VerifyAdopt streams the existing object and calculates its digest.
func VerifyAdopt() AdoptPolicy {
	return AdoptPolicy{mode: "verify"}
}

// DeclareAdopt trusts the supplied digest after checking the object size.
func DeclareAdopt(sha256 string, sizeBytes uint64) AdoptPolicy {
	return AdoptPolicy{mode: "declare", sha256: sha256, size: sizeBytes}
}

// Adopt registers caller-owned external content without copying it.
func (client *Client) Adopt(
	ctx context.Context,
	path string,
	key string,
	policy AdoptPolicy,
	options WriteOptions,
) (Node, error) {
	var declaredSHA256 *string
	var declaredSize *uint64
	if policy.mode == "declare" {
		declaredSHA256 = stringPointer(policy.sha256)
		declaredSize = &policy.size
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Adopt(
			operationID,
			path,
			key,
			policy.mode,
			declaredSHA256,
			declaredSize,
			bindingWriteOptions(options),
		)
	})
	if err != nil {
		return Node{}, err
	}
	return decodeJSONOutcome[Node](outcome)
}

// GCOrphans scans managed prefixes and optionally deletes unreferenced, old objects.
func (client *Client) GCOrphans(ctx context.Context, options GcOptions) (GcReport, error) {
	graceNanos, err := positiveDurationNanos(options.GracePeriod, "orphan_grace")
	if err != nil {
		return GcReport{}, err
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.GcOrphans(
			operationID,
			graceNanos,
			options.BatchSize,
			options.DryRun,
		)
	})
	if err != nil {
		return GcReport{}, err
	}
	return decodeJSONOutcome[GcReport](outcome)
}
