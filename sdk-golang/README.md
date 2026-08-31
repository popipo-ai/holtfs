# HoltFS Go SDK

Async-operation-aware Go facade for HoltFS. The public API uses `context.Context`, owned `[]byte`, Go value types, and `*FsError`; UniFFI-generated bindings stay under `internal/`.

## Supported platform

- Linux x86-64 with `CGO_ENABLED=1`.
- Go 1.23 through 1.25 are exercised as clean package consumers in CI.
- Release archives carry the native static library, so installed applications do not download code at runtime.
- glibc is the default. musl consumers build with `-tags holtfs_musl` and the musl release archive.

Extract the matching release archive and use that directory as the module source. The archive—not a
plain source checkout—contains the required native static library. Do not mix bindings and native
assets from different releases.

When developing from this repository, use `make test-sdk-go`; that target builds and places the private native library before running `go vet` and the race detector.

## Quickstart

The database file must be provisioned before normal runtime use. `Migrate: true` is convenient for this isolated example; production deployments should run `holtfs migrate` with a migration role and grant the runtime role access only to the HoltFS-owned schema.

```go
package main

import (
	"context"
	"fmt"
	"log"

	holtfs "github.com/popipo-ai/holtfs/sdk-golang"
)

func main() {
	ctx := context.Background()
	client, err := holtfs.Open(ctx, holtfs.Config{
		Database: holtfs.DatabaseConfig{URL: "sqlite:///tmp/holtfs.db?mode=rwc"},
		Storage:  holtfs.StorageConfig{Kind: holtfs.StorageMemory},
		Migrate:  true,
	}, "00000000-0000-0000-0000-000000000001", "agent:example")
	if err != nil {
		log.Fatal(err)
	}
	defer func() {
		if err := client.Close(); err != nil {
			log.Printf("close HoltFS: %v", err)
		}
	}()

	if _, err := client.Mkdir(ctx, "/notes", true); err != nil {
		log.Fatal(err)
	}
	if _, err := client.Write(ctx, "/notes/hello.txt", []byte("hello\n"), holtfs.WriteOptions{}); err != nil {
		log.Fatal(err)
	}
	content, err := client.Read(ctx, "/notes/hello.txt")
	if err != nil {
		log.Fatal(err)
	}
	fmt.Print(string(content.Data))
}
```

Every I/O method accepts a context. Cancellation returns the context cause only after the native future has settled. `Close` is concurrency-safe and idempotent. A Go finalizer is installed only as a best-effort leak safety net; callers must not rely on it for lifecycle completion.

`holtfs.BuiltinCommandCatalog()` returns the canonical Rust L2 shell catalog without opening a client or touching a database or storage adapter. Use its `SurfaceID`, `SurfaceVersion`, and `Fingerprint` to cache or compare agent tool descriptions. The catalog reports statically registered commands; runtime backend support remains a separate capability check.

## Errors and storage

Use `errors.As(err, &failure)` with `var failure *holtfs.FsError` to inspect `Code`, `Message`, `Hint`, `Path`, `Constraint`, and `Retryable`. Configuration debug formatting redacts database and S3 credentials.

Memory storage is intended for tests. Local storage requires a dedicated root. S3-compatible storage should use a bucket/prefix and credentials restricted to that prefix; the runtime database role should have no permissions outside the HoltFS-owned schema.

See the repository [SDK and release guide](https://github.com/popipo-ai/holtfs/blob/main/docs/sdk.md) for transaction limits, migration roles,
browser upload, adopt/GC, checksums, and the complete compatibility matrix.
