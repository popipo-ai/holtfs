//go:build linux && amd64 && cgo

package holtfs

import (
	"errors"
	"fmt"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

// ErrClosed is returned when an operation starts after Client.Close.
var ErrClosed = errors.New("holtfs client is closed")

// FsError is the stable, machine-readable HoltFS error contract.
type FsError struct {
	Code       string
	Message    string
	Hint       *string
	Path       *string
	Constraint *string
	Retryable  bool
}

func (failure *FsError) Error() string {
	if failure == nil {
		return "<nil>"
	}
	return fmt.Sprintf("%s: %s", failure.Code, failure.Message)
}

func bindingError(failure *bindings.FfiError) error {
	if failure == nil {
		return nil
	}
	return &FsError{
		Code:       failure.Code,
		Message:    failure.Message,
		Hint:       cloneString(failure.Hint),
		Path:       cloneString(failure.Path),
		Constraint: cloneString(failure.Constraint),
		Retryable:  failure.Retryable,
	}
}

func configError(message string, constraint string) *FsError {
	return &FsError{
		Code:       "invalid_input",
		Message:    message,
		Constraint: stringPointer(constraint),
		Retryable:  false,
	}
}

func internalError(message string) *FsError {
	return &FsError{
		Code:       "internal",
		Message:    message,
		Constraint: stringPointer("ffi_boundary"),
		Retryable:  false,
	}
}

func cloneString(value *string) *string {
	if value == nil {
		return nil
	}
	cloned := *value
	return &cloned
}
