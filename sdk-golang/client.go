//go:build linux && amd64 && cgo

package holtfs

import (
	"context"
	"errors"
	"fmt"
	"runtime"
	"sync"
	"sync/atomic"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

// WriteOptions controls a whole-file write.
type WriteOptions struct {
	BaseRevisionID string
	MimeType       string
	IdempotencyKey string
}

// FileContent is an owned file read result.
type FileContent struct {
	Data     []byte
	MimeType string
	Inline   bool
}

// ShellResult is one restricted shell execution result.
type ShellResult struct {
	Status uint8
	Stdout []byte
	Stderr string
}

// Client is a concurrency-safe facade bound to one workspace and actor.
type Client struct {
	bridge      *bindings.HoltFsBridge
	maxFileSize uint64
	nextID      atomic.Uint64

	lifecycle sync.Mutex
	closing   bool
	closeDone chan struct{}
	closeErr  error
	active    sync.WaitGroup
}

// Open constructs and opens a workspace client.
func Open(ctx context.Context, config Config, workspace string, actor string) (*Client, error) {
	if ctx == nil {
		return nil, configError("context must not be nil", "context")
	}
	if err := contextCause(ctx); err != nil {
		return nil, err
	}
	ffiConfig, err := config.bindingConfig()
	if err != nil {
		return nil, err
	}
	bridge, panicErr := safeCall(func() *bindings.HoltFsBridge {
		return bindings.NewHoltFsBridge(ffiConfig, workspace, actor)
	})
	if panicErr != nil {
		return nil, panicErr
	}
	client := &Client{
		bridge:      bridge,
		maxFileSize: ffiConfig.MaxFileSize,
		closeDone:   make(chan struct{}),
	}
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiVoidOutcome {
		return bridge.Open(operationID)
	})
	if err != nil {
		_ = client.Close()
		return nil, err
	}
	if err := bindingError(outcome.Error); err != nil {
		_ = client.Close()
		return nil, err
	}
	runtime.SetFinalizer(client, closeUnreferencedClient)
	return client, nil
}

func closeUnreferencedClient(client *Client) {
	_ = client.Close()
}

// Mkdir creates one directory, optionally creating missing parents.
func (client *Client) Mkdir(ctx context.Context, path string, parents bool) (Node, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Mkdir(operationID, path, parents)
	})
	if err != nil {
		return Node{}, err
	}
	return decodeJSONOutcome[Node](outcome)
}

// Write replaces or creates an entire file.
func (client *Client) Write(ctx context.Context, path string, content []byte, options WriteOptions) (Node, error) {
	owned := append([]byte(nil), content...)
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Write(
			operationID,
			path,
			owned,
			bindingWriteOptions(options),
		)
	})
	if err != nil {
		return Node{}, err
	}
	return decodeJSONOutcome[Node](outcome)
}

// Read returns an owned copy of a file's bytes and metadata.
func (client *Client) Read(ctx context.Context, path string) (FileContent, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiReadOutcome {
		return client.bridge.Read(operationID, path)
	})
	if err != nil {
		return FileContent{}, err
	}
	if err := bindingError(outcome.Error); err != nil {
		return FileContent{}, err
	}
	return FileContent{
		Data:     append([]byte(nil), outcome.Data...),
		MimeType: outcome.MimeType,
		Inline:   outcome.Inline,
	}, nil
}

// Capabilities reports the workspace's capability declaration (spec 0019 §6): the
// revision-chain profile and storage presign support, synthesized once at open.
func (client *Client) Capabilities(ctx context.Context) (Capabilities, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiJsonOutcome {
		return client.bridge.Capabilities(operationID)
	})
	if err != nil {
		return Capabilities{}, err
	}
	return decodeJSONOutcome[Capabilities](outcome)
}

// Exec executes one source through the restricted Rust shell.
func (client *Client) Exec(ctx context.Context, source string) (ShellResult, error) {
	outcome, err := runOperation(ctx, client, func(operationID uint64) bindings.FfiShellOutcome {
		return client.bridge.Exec(operationID, source)
	})
	if err != nil {
		return ShellResult{}, err
	}
	if err := bindingError(outcome.Error); err != nil {
		return ShellResult{}, err
	}
	return ShellResult{
		Status: outcome.Status,
		Stdout: append([]byte(nil), outcome.Stdout...),
		Stderr: outcome.Stderr,
	}, nil
}

// Close is idempotent, rejects new work, cancels active operations, and waits for settlement.
func (client *Client) Close() error {
	if client == nil {
		return nil
	}
	runtime.SetFinalizer(client, nil)
	client.lifecycle.Lock()
	if client.closing {
		done := client.closeDone
		client.lifecycle.Unlock()
		<-done
		client.lifecycle.Lock()
		err := client.closeErr
		client.lifecycle.Unlock()
		return err
	}
	client.closing = true
	bridge := client.bridge
	client.lifecycle.Unlock()

	var closeErr error
	if bridge != nil {
		outcome, panicErr := safeCall(bridge.Close)
		if panicErr != nil {
			closeErr = panicErr
		} else {
			closeErr = bindingError(outcome.Error)
		}
	}
	client.active.Wait()
	if bridge != nil {
		_, destroyErr := safeCall(func() struct{} {
			bridge.Destroy()
			return struct{}{}
		})
		closeErr = errors.Join(closeErr, destroyErr)
	}

	client.lifecycle.Lock()
	client.bridge = nil
	client.closeErr = closeErr
	close(client.closeDone)
	client.lifecycle.Unlock()
	return closeErr
}

type operationResult[T any] struct {
	value T
	err   error
}

func runOperation[T any](
	ctx context.Context,
	client *Client,
	call func(operationID uint64) T,
) (T, error) {
	var zero T
	if ctx == nil {
		return zero, configError("context must not be nil", "context")
	}
	if err := contextCause(ctx); err != nil {
		return zero, err
	}
	operationID, err := client.beginOperation()
	if err != nil {
		return zero, err
	}
	defer client.active.Done()

	resultChannel := make(chan operationResult[T], 1)
	go func() {
		value, callErr := safeCall(func() T { return call(operationID) })
		if callErr != nil {
			_, _ = safeCall(func() bool { return client.bridge.AbandonOperation(operationID) })
		}
		resultChannel <- operationResult[T]{value: value, err: callErr}
	}()
	return awaitOperation(ctx, resultChannel, func() {
		_, _ = safeCall(func() bool { return client.bridge.CancelOperation(operationID) })
	})
}

func awaitOperation[T any](
	ctx context.Context,
	resultChannel <-chan operationResult[T],
	cancel func(),
) (T, error) {
	var zero T
	select {
	case result := <-resultChannel:
		return result.value, result.err
	case <-ctx.Done():
		cancel()
		<-resultChannel
		return zero, contextCause(ctx)
	}
}

func (client *Client) beginOperation() (uint64, error) {
	if client == nil {
		return 0, ErrClosed
	}
	client.lifecycle.Lock()
	defer client.lifecycle.Unlock()
	if client.closing || client.bridge == nil {
		return 0, ErrClosed
	}
	operationID := client.nextID.Add(1)
	if operationID == 0 {
		operationID = client.nextID.Add(1)
	}
	outcome, panicErr := safeCall(func() bindings.FfiVoidOutcome {
		return client.bridge.BeginOperation(operationID)
	})
	if panicErr != nil {
		_, _ = safeCall(func() bool { return client.bridge.AbandonOperation(operationID) })
		return 0, panicErr
	}
	if err := bindingError(outcome.Error); err != nil {
		return 0, err
	}
	client.active.Add(1)
	return operationID, nil
}

func safeCall[T any](call func() T) (value T, err error) {
	defer func() {
		if recovered := recover(); recovered != nil {
			err = internalError(fmt.Sprintf("generated FFI call panicked: %T", recovered))
		}
	}()
	return call(), nil
}

func contextCause(ctx context.Context) error {
	if cause := context.Cause(ctx); cause != nil {
		return cause
	}
	return ctx.Err()
}

func optionalString(value string) *string {
	if value == "" {
		return nil
	}
	return stringPointer(value)
}
