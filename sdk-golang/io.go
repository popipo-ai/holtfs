//go:build linux && amd64 && cgo

package holtfs

import (
	"bytes"
	"context"
	"fmt"
	"io"
)

// ReadInfo describes bytes copied by ReadTo without retaining a second public copy.
type ReadInfo struct {
	SizeBytes int64
	MimeType  string
	Inline    bool
}

// ReadTo copies a complete file to writer. It never exposes partial-read filesystem semantics.
func (client *Client) ReadTo(ctx context.Context, path string, writer io.Writer) (ReadInfo, error) {
	if writer == nil {
		return ReadInfo{}, configError("writer must not be nil", "writer")
	}
	content, err := client.Read(ctx, path)
	if err != nil {
		return ReadInfo{}, err
	}
	written, err := io.Copy(writer, bytes.NewReader(content.Data))
	if err != nil {
		return ReadInfo{}, fmt.Errorf("copy HoltFS content to writer: %w", err)
	}
	return ReadInfo{
		SizeBytes: written,
		MimeType:  content.MimeType,
		Inline:    content.Inline,
	}, nil
}

// WriteFrom consumes one bounded reader and commits exactly one whole-file write.
func (client *Client) WriteFrom(
	ctx context.Context,
	path string,
	reader io.Reader,
	options WriteOptions,
) (Node, error) {
	if reader == nil {
		return Node{}, configError("reader must not be nil", "reader")
	}
	if client == nil || client.maxFileSize == 0 {
		return Node{}, ErrClosed
	}
	if ctx == nil {
		return Node{}, configError("context must not be nil", "context")
	}
	if err := contextCause(ctx); err != nil {
		return Node{}, err
	}
	limit := int64(client.maxFileSize) + 1
	content, err := io.ReadAll(io.LimitReader(reader, limit))
	if err != nil {
		return Node{}, fmt.Errorf("read whole-file input: %w", err)
	}
	if uint64(len(content)) > client.maxFileSize {
		return Node{}, &FsError{
			Code:       "quota_exceeded",
			Message:    "reader content exceeds max_file_size",
			Constraint: stringPointer("max_file_size"),
			Retryable:  false,
		}
	}
	if err := contextCause(ctx); err != nil {
		return Node{}, err
	}
	return client.Write(ctx, path, content, options)
}
