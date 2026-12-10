package holtfspg

import (
	"context"
	"database/sql"
	"fmt"
	"sync/atomic"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// Executor is the minimal database surface the client relies on.
//
// HostTransaction reports whether the executor already sits inside a host
// transaction. Every kernel call on such an executor is wrapped in a
// SAVEPOINT so a kernel error never poisons the outer business transaction.
type Executor interface {
	QueryValue(ctx context.Context, sql string, args ...any) (any, error)
	Exec(ctx context.Context, sql string, args ...any) error
	HostTransaction() bool
}

// SavepointCounter is a monotonic, concurrency-safe SAVEPOINT suffix allocator.
type SavepointCounter struct {
	value atomic.Uint64
}

// Next returns the next savepoint sequence number.
func (c *SavepointCounter) Next() uint64 {
	return c.value.Add(1)
}

// runInSavepoint runs fn inside `SAVEPOINT holtfs_op_<seq>` when the executor
// belongs to a host transaction. Autocommit executors issue no extra round
// trip.
//
// Cleanup uses a cancellation-detached context so a cancelled caller still
// releases the savepoint. The original error is returned so the caller can map
// it to the operation-specific *Error.
func runInSavepoint[T any](
	ctx context.Context,
	executor Executor,
	counter *SavepointCounter,
	fn func() (T, error),
) (T, error) {
	var zero T
	if executor == nil {
		return zero, invalidInputError("executor is required", "executor")
	}
	if !executor.HostTransaction() {
		return fn()
	}
	name := fmt.Sprintf("holtfs_op_%d", counter.Next())
	if err := executor.Exec(ctx, "SAVEPOINT "+name); err != nil {
		return zero, err
	}
	cleanupCtx := context.WithoutCancel(ctx)
	value, err := fn()
	if err == nil {
		if releaseErr := executor.Exec(cleanupCtx, "RELEASE SAVEPOINT "+name); releaseErr != nil {
			return zero, releaseErr
		}
		return value, nil
	}
	// Rollback is best-effort: the original mapped error is the useful one.
	_ = executor.Exec(cleanupCtx, "ROLLBACK TO SAVEPOINT "+name)
	_ = executor.Exec(cleanupCtx, "RELEASE SAVEPOINT "+name)
	return zero, err
}

// ---------------------------------------------------------------------------
// pgx/v5 adapters
// ---------------------------------------------------------------------------

type pgxPoolExecutor struct {
	pool *pgxpool.Pool
}

// PgxPoolExecutor adapts an autocommit pgxpool.Pool.
func PgxPoolExecutor(pool *pgxpool.Pool) Executor {
	return &pgxPoolExecutor{pool: pool}
}

func (e *pgxPoolExecutor) QueryValue(ctx context.Context, query string, args ...any) (any, error) {
	var value any
	err := e.pool.QueryRow(ctx, query, args...).Scan(&value)
	return value, err
}

func (e *pgxPoolExecutor) Exec(ctx context.Context, query string, args ...any) error {
	_, err := e.pool.Exec(ctx, query, args...)
	return err
}

func (e *pgxPoolExecutor) HostTransaction() bool { return false }

type pgxConnExecutor struct {
	conn   *pgx.Conn
	hostTx bool
}

// PgxConnExecutor adapts a pgx.Conn. Pass hostTx=true when the connection is
// already inside an explicit transaction.
func PgxConnExecutor(conn *pgx.Conn, hostTx bool) Executor {
	return &pgxConnExecutor{conn: conn, hostTx: hostTx}
}

func (e *pgxConnExecutor) QueryValue(ctx context.Context, query string, args ...any) (any, error) {
	var value any
	err := e.conn.QueryRow(ctx, query, args...).Scan(&value)
	return value, err
}

func (e *pgxConnExecutor) Exec(ctx context.Context, query string, args ...any) error {
	_, err := e.conn.Exec(ctx, query, args...)
	return err
}

func (e *pgxConnExecutor) HostTransaction() bool { return e.hostTx }

type pgxTxExecutor struct {
	tx pgx.Tx
}

// PgxTxExecutor adapts a host pgx.Tx and enables the SAVEPOINT protocol.
func PgxTxExecutor(tx pgx.Tx) Executor {
	return &pgxTxExecutor{tx: tx}
}

func (e *pgxTxExecutor) QueryValue(ctx context.Context, query string, args ...any) (any, error) {
	var value any
	err := e.tx.QueryRow(ctx, query, args...).Scan(&value)
	return value, err
}

func (e *pgxTxExecutor) Exec(ctx context.Context, query string, args ...any) error {
	_, err := e.tx.Exec(ctx, query, args...)
	return err
}

func (e *pgxTxExecutor) HostTransaction() bool { return true }

// ---------------------------------------------------------------------------
// database/sql adapters
// ---------------------------------------------------------------------------

type stdSQLDBExecutor struct {
	db *sql.DB
}

// StdSQLDBExecutor adapts an autocommit *sql.DB. It works with pgx/v5/stdlib
// and any other pure-Go PostgreSQL driver using `$1..$N` placeholders.
func StdSQLDBExecutor(db *sql.DB) Executor {
	return &stdSQLDBExecutor{db: db}
}

func (e *stdSQLDBExecutor) QueryValue(ctx context.Context, query string, args ...any) (any, error) {
	var value any
	err := e.db.QueryRowContext(ctx, query, args...).Scan(&value)
	return value, err
}

func (e *stdSQLDBExecutor) Exec(ctx context.Context, query string, args ...any) error {
	_, err := e.db.ExecContext(ctx, query, args...)
	return err
}

func (e *stdSQLDBExecutor) HostTransaction() bool { return false }

type stdSQLTxExecutor struct {
	tx *sql.Tx
}

// StdSQLTxExecutor adapts a host *sql.Tx and enables the SAVEPOINT protocol.
func StdSQLTxExecutor(tx *sql.Tx) Executor {
	return &stdSQLTxExecutor{tx: tx}
}

func (e *stdSQLTxExecutor) QueryValue(ctx context.Context, query string, args ...any) (any, error) {
	var value any
	err := e.tx.QueryRowContext(ctx, query, args...).Scan(&value)
	return value, err
}

func (e *stdSQLTxExecutor) Exec(ctx context.Context, query string, args ...any) error {
	_, err := e.tx.ExecContext(ctx, query, args...)
	return err
}

func (e *stdSQLTxExecutor) HostTransaction() bool { return true }

var (
	_ Executor = (*pgxPoolExecutor)(nil)
	_ Executor = (*pgxConnExecutor)(nil)
	_ Executor = (*pgxTxExecutor)(nil)
	_ Executor = (*stdSQLDBExecutor)(nil)
	_ Executor = (*stdSQLTxExecutor)(nil)
)
