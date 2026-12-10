# holtfs-pg (Go)

A zero-FFI, zero-cgo Go thin client for the HoltFS PostgreSQL static-function
kernel. No Rust static library, no C headers, no native compilation: the whole
module is pure Go over the PostgreSQL wire protocol.

```go
import holtfspg "github.com/popipo-ai/holtfs/sdk-go-pg"
```

- Module: `github.com/popipo-ai/holtfs/sdk-go-pg`
- Go: **1.23+**
- Driver: [`github.com/jackc/pgx/v5`](https://github.com/jackc/pgx) (`pgxpool`,
  `pgx.Tx`, `database/sql` via `pgx/v5/stdlib`)
- Build: works with `CGO_ENABLED=0` on `linux/amd64`, `linux/arm64`,
  `darwin/arm64`, and `windows/amd64`

Files live in PostgreSQL with an audit log; external bytes live in object
storage. The client both speaks the kernel and optionally enforces the
`managed | borrowed` storage boundary.

## Zero-cgo install

```bash
CGO_ENABLED=0 go get github.com/popipo-ai/holtfs/sdk-go-pg
```

The only direct dependency is pgx v5. pgx is pure Go, so cross-compilation
needs no C toolchain:

```bash
CGO_ENABLED=0 GOOS=linux   GOARCH=amd64 go build ./...
CGO_ENABLED=0 GOOS=linux   GOARCH=arm64 go build ./...
CGO_ENABLED=0 GOOS=darwin  GOARCH=arm64 go build ./...
CGO_ENABLED=0 GOOS=windows GOARCH=amd64 go build ./...
```

## Open a client

`Open` performs the read-only `capabilities()` handshake and fails closed when
the kernel contract is missing or incompatible. It never executes DDL.

```go
package main

import (
	"context"
	"log"

	"github.com/jackc/pgx/v5/pgxpool"
	holtfspg "github.com/popipo-ai/holtfs/sdk-go-pg"
)

func main() {
	ctx := context.Background()
	pool, err := pgxpool.New(ctx, "postgres://app@127.0.0.1/host")
	if err != nil {
		log.Fatal(err)
	}
	defer pool.Close()

	client, err := holtfspg.Open(ctx, holtfspg.Config{
		Executor:    holtfspg.PgxPoolExecutor(pool),
		WorkspaceID: "0198c511-4328-7a41-8ea2-cb554956d245",
		Actor:       "agent:demo/1",
		Schema:      "holtfs",
		Storage:     holtfspg.NewMemoryStorage(holtfspg.MemoryStorageOptions{Presign: true}),
	})
	if err != nil {
		log.Fatal(err)
	}

	if _, err := client.Mkdir(ctx, "/notes", true, holtfspg.WriteOptions{}); err != nil {
		log.Fatal(err)
	}
	if _, err := client.Write(ctx, "/notes/a.md", []byte("# hello\n"), holtfspg.WriteOptions{
		MimeType: "text/markdown",
	}); err != nil {
		log.Fatal(err)
	}
}
```

## Host transactions (`WithTx`)

Pass an executor that is already inside a host transaction. Every kernel read
and write is then wrapped in `SAVEPOINT holtfs_op_<n>`: a kernel error rolls
back to the savepoint and releases it, so the surrounding business transaction
stays usable. Autocommit executors issue no extra round trips.

### pgx/v5

```go
tx, err := pool.Begin(ctx)
if err != nil {
	return err
}
defer tx.Rollback(ctx)

scoped := client.WithTx(holtfspg.PgxTxExecutor(tx))
if _, err := tx.Exec(ctx, `INSERT INTO host_orders (status) VALUES ($1)`, "open"); err != nil {
	return err
}
if _, err := scoped.Write(ctx, "/notes/order.md", []byte("order\n"), holtfspg.WriteOptions{}); err != nil {
	return err
}
return tx.Commit(ctx)
```

`client.WithPgxTx(tx)` is a convenience wrapper.

### database/sql

```go
tx, err := db.BeginTx(ctx, nil)
if err != nil {
	return err
}
defer tx.Rollback()

scoped := client.WithTx(holtfspg.StdSQLTxExecutor(tx))
// or: scoped := client.WithSQLTx(tx)
if _, err := tx.ExecContext(ctx, `INSERT INTO host_orders (status) VALUES ($1)`, "open"); err != nil {
	return err
}
if _, err := scoped.Write(ctx, "/notes/order.md", []byte("order\n"), holtfspg.WriteOptions{}); err != nil {
	return err
}
return tx.Commit()
```

`StdSQLDBExecutor` accepts any pure-Go `$1..$N` PostgreSQL driver; the tests
run against `pgx/v5/stdlib`.

## Storage adapters

External content is addressed with an `ObjectLocator`:

- `ManagedLocator("content/<sha256>")` — HoltFS-owned; a configured
  `ManagedPrefix` is prepended physically.
- `BorrowedLocator("imports/a.bin")` — host-owned; keys pass through untouched
  and are never prefixed.

`GuardStorageBackend` enforces the locator defense mechanically: borrowed
objects never accept `Put`, `Copy` destinations, `Delete`, or `PresignPut`;
presigned PUT is limited to managed `staging/` keys.

```go
storage := holtfspg.NewMemoryStorage(holtfspg.MemoryStorageOptions{Presign: true})
storage.SeedBorrowed("imports/a.bin", []byte("host bytes"), time.Now().UTC())

s3 := holtfspg.NewS3Storage(myS3Client, holtfspg.S3StorageOptions{
	StoragePrefixOptions: holtfspg.StoragePrefixOptions{ManagedPrefix: "tenant-a"},
	Bucket:               "workspace-bucket",
	Presigner:            myPresigner,
})
oss := holtfspg.NewOSSStorage(myOSSClient, holtfspg.StoragePrefixOptions{ManagedPrefix: "tenant-a"})
supabase := holtfspg.NewSupabaseStorage(myBucket, holtfspg.SupabaseStorageOptions{
	Presigner: mySupabasePresigner,
})
```

`S3Client`, `S3Presigner`, `OSSClient`, `SupabaseBucketClient`, and
`SupabasePresigner` are small structural interfaces, so the AWS SDK for Go v2,
Alibaba Cloud OSS, and Supabase clients can be adapted without adding heavy
dependencies here.

## Programmable virtual Bash

`Bash` is a capability sandbox, not an execution sandbox: it never runs host
processes. It supports quoting, `;`, `&&`, `||`, `|`, and `echo`-only `>` /
`>>`; `$VAR`, `$(...)`, backticks, `<`, `&`, `2>`, and compound keywords are
rejected with `unsupported_syntax`.

```go
bash := holtfspg.NewBash(client, holtfspg.BashOptions{
	WriteMode: holtfspg.WriteModeStaging,
})

err := bash.RegisterCommand("orders", "list host orders by status",
	func(ctx context.Context, command holtfspg.CommandContext) (holtfspg.CommandResult, error) {
		// query the host's business table here; the command participates in
		// `;`, `&&`, `||`, and `|` like a builtin.
		return holtfspg.CommandOutput("42\topen\n"), nil
	})

result := bash.Execute(ctx, "orders --status open | grep open")
```

Write modes:

- `WriteModeDirect` — writes land immediately (or inside the host transaction).
- `WriteModeStaging` — writes collect in a staging session that is invisible to
  other readers until `CommitStaging`; `StagingInfo` and `AbortStaging` are
  available.
- `WriteModeReadOnly` — every write command is rejected.

Builtins: `ls`, `tree`, `stat`, `find`, `cat`, `head`, `tail`, `wc`, `url`,
`grep`, `echo`, `mkdir`, `mv`, `cp`, `rm`, `restore`, `log`, `undo`, `edit`,
`diff`, `savepoint`.

## Agent tool

`NewBashTool` wraps a `Bash` in a standard JSON-Schema tool with a refined
`skills/holtfs/` prompt, the current write mode, the command list, and a
UTF-8-rune-safe output budget.

```go
tool := holtfspg.NewBashTool(bash, holtfspg.BashToolOptions{
	MaxOutputChars: 16_000,
})
// tool.Name(), tool.Description(), tool.InputSchema(), tool.InputSchemaJSON()
result := tool.Execute(ctx, "orders --status open")
fmt.Println(result.Stdout, result.Truncated, result.OutputChars)
```

## Errors

Every failure is a structured `*holtfspg.Error` with the six stable fields
`code`, `message`, `hint`, `path`, `constraint`, and `retryable`.

```go
if fsErr, ok := holtfspg.AsError(err); ok {
	switch fsErr.Code {
	case "not_found":
		// list the parent, then retry
	case "conflict":
		// re-read before retrying
	}
	log.Println(fsErr.JSONLine()) // one JSON object + newline
}
```

Only `SQLSTATE` and the sanitized kernel `DETAIL` JSON are used to build the
error. Driver messages, `WHERE`/`CONTEXT`, table names, and SQL fragments are
never copied into the returned error; the original driver error remains
available through `Unwrap()` for host logging.

## Verification

```bash
CGO_ENABLED=0 go vet ./...
CGO_ENABLED=0 go test -skip '^TestPG17' ./...
go test -race -skip '^TestPG17' ./...

# Real PostgreSQL 17, three kernel arms (managed, bound-full,
# bound-current-only) and both pgx/v5 and database/sql drivers.
make test-sdk-go-pg-contract
```

## License

Dual-licensed under Apache-2.0 or MIT, at your option.
