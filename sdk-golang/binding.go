//go:build linux && amd64 && cgo

package holtfs

import (
	"encoding/json"
	"fmt"
	"time"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

func bindingWriteOptions(options WriteOptions) bindings.FfiWriteOptions {
	return bindings.FfiWriteOptions{
		BaseRevisionId: optionalString(options.BaseRevisionID),
		MimeType:       optionalString(options.MimeType),
		IdempotencyKey: optionalString(options.IdempotencyKey),
	}
}

func decodeJSONOutcome[T any](outcome bindings.FfiJsonOutcome) (T, error) {
	var value T
	if err := bindingError(outcome.Error); err != nil {
		return value, err
	}
	if err := json.Unmarshal([]byte(outcome.Json), &value); err != nil {
		return value, internalError(fmt.Sprintf("decode FFI result: %v", err))
	}
	return value, nil
}

func positiveDurationNanos(value time.Duration, constraint string) (uint64, error) {
	if value <= 0 {
		return 0, configError(constraint+" must be positive", constraint)
	}
	return uint64(value), nil
}
