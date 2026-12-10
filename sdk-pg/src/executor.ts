/** Minimal database executor abstraction and the host-transaction SAVEPOINT protocol. */

/** One query result (the subset of `pg.QueryResult` this client relies on). */
export interface PgQueryResult<R> {
  readonly rows: readonly R[];
}

/**
 * Structural executor accepted by {@link HoltFsPgClient}.
 *
 * A `pg.Pool`, `pg.PoolClient`, or any Drizzle `$client` satisfies it directly.
 * `hostTransaction` marks an executor already inside a host transaction; every
 * kernel call is then wrapped in a `SAVEPOINT` (0024 §5.3).
 */
export interface PgExecutor {
  query<R = Record<string, unknown>>(
    text: string,
    values?: readonly unknown[],
  ): Promise<PgQueryResult<R>>;
  readonly hostTransaction?: boolean;
}

/** Monotonic per-client SAVEPOINT suffix allocator. */
export class SavepointCounter {
  #value = 0;

  next(): number {
    this.#value += 1;
    return this.#value;
  }
}

/**
 * Run `operation` inside `SAVEPOINT holtfs_op_<seq>` when the executor belongs
 * to a host transaction. Autocommit executors issue no extra round trip.
 *
 * On failure the savepoint is rolled back and released before the original
 * (already mapped) error is rethrown, so the host transaction stays usable.
 */
export async function runInSavepoint<T>(
  executor: PgExecutor,
  counter: SavepointCounter,
  operation: () => Promise<T>,
): Promise<T> {
  if (executor.hostTransaction !== true) {
    return operation();
  }
  const name = `holtfs_op_${counter.next()}`;
  await executor.query(`SAVEPOINT ${name}`);
  try {
    const result = await operation();
    await executor.query(`RELEASE SAVEPOINT ${name}`);
    return result;
  } catch (error) {
    try {
      await executor.query(`ROLLBACK TO SAVEPOINT ${name}`);
      await executor.query(`RELEASE SAVEPOINT ${name}`);
    } catch {
      // The rollback is best-effort: the original mapped error is the useful one.
    }
    throw error;
  }
}

/** Wrap a connection pool (autocommit mode). */
export function poolExecutor(pool: {
  query<R = Record<string, unknown>>(
    text: string,
    values?: readonly unknown[],
  ): Promise<PgQueryResult<R>>;
}): PgExecutor {
  return {
    query: (text, values) => pool.query(text, values),
    hostTransaction: false,
  };
}

/** Wrap an already-checked-out transaction client. */
export function transactionExecutor(client: {
  query<R = Record<string, unknown>>(
    text: string,
    values?: readonly unknown[],
  ): Promise<PgQueryResult<R>>;
}): PgExecutor {
  return {
    query: (text, values) => client.query(text, values),
    hostTransaction: true,
  };
}

interface DrizzleLike {
  readonly $client?: unknown;
  readonly session?: { readonly client?: unknown };
  readonly execute?: (query: unknown) => Promise<unknown>;
  readonly query?: (text: string, values?: readonly unknown[]) => Promise<unknown>;
}

/** Binder used by the `execute`-only Drizzle fallback. */
export type DrizzleSqlRaw = (text: string, values?: readonly unknown[]) => unknown;

function executorFromQuery(
  query: (text: string, values?: readonly unknown[]) => Promise<unknown>,
  hostTransaction: boolean,
): PgExecutor {
  return {
    query: async <R>(text: string, values?: readonly unknown[]): Promise<PgQueryResult<R>> => {
      const result = await query(text, values);
      return { rows: normalizeRows<R>(result) };
    },
    hostTransaction,
  };
}

function normalizeRows<R>(result: unknown): readonly R[] {
  if (Array.isArray(result)) {
    return result as readonly R[];
  }
  if (typeof result === "object" && result !== null && "rows" in result) {
    const rows = (result as { rows?: unknown }).rows;
    if (Array.isArray(rows)) {
      return rows as readonly R[];
    }
  }
  return [];
}

/**
 * Adapt a Drizzle database or transaction object.
 *
 * - `tx.$client` (node-postgres driver) is used when present.
 * - Otherwise `execute` is called with `sqlRaw(text)`; pass the driver's
 *   `sql.raw` helper as the second argument.
 *
 * Pass `hostTransaction: true` for `db.transaction(async (tx) => …)` handles so
 * every kernel call is wrapped in a savepoint.
 */
export function drizzleExecutor(
  dbOrTx: unknown,
  sqlRaw?: DrizzleSqlRaw,
  options: { readonly hostTransaction?: boolean } = {},
): PgExecutor {
  const hostTransaction = options.hostTransaction ?? false;
  if (typeof dbOrTx !== "object" || dbOrTx === null) {
    throw new TypeError("drizzleExecutor expects a Drizzle database or transaction object");
  }
  const candidate = dbOrTx as DrizzleLike;
  const clients = [
    candidate.$client,
    candidate.session?.client,
    candidate,
  ];
  for (const possible of clients) {
    if (
      possible !== undefined &&
      possible !== null &&
      typeof (possible as DrizzleLike).query === "function"
    ) {
      const query = (possible as DrizzleLike).query?.bind(possible);
      if (query !== undefined) {
        return executorFromQuery((text, values) => query(text, values), hostTransaction);
      }
    }
  }
  if (typeof candidate.execute === "function" && sqlRaw !== undefined) {
    const execute = candidate.execute.bind(candidate);
    return executorFromQuery((text, values) => {
      if (values !== undefined && values.length > 0 && sqlRaw.length < 2) {
        throw new TypeError(
          "the execute-only Drizzle adapter needs a (text, values) binder; pass tx.$client or a two-argument sqlRaw",
        );
      }
      return execute(sqlRaw(text, values));
    }, hostTransaction);
  }
  throw new TypeError(
    "drizzleExecutor needs `$client.query`, `query`, or `execute` plus an sql.raw helper",
  );
}
