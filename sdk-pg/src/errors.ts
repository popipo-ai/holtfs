/** Structured HoltFS errors and the SQLSTATE/DETAIL unwrapping contract. */

/** The six stable fields every HoltFS error carries (0024 §5.2). */
export interface FsErrorFields {
  readonly code: string;
  readonly message: string;
  readonly hint: string | null;
  readonly path: string | null;
  readonly constraint: string | null;
  readonly retryable: boolean;
}

/** Stable, machine-readable filesystem failure. */
export class HoltFsError extends Error implements FsErrorFields {
  readonly code: string;
  readonly hint: string | null;
  readonly path: string | null;
  readonly constraint: string | null;
  readonly retryable: boolean;

  constructor(fields: FsErrorFields, options?: ErrorOptions) {
    super(fields.message, options);
    this.name = "HoltFsError";
    this.code = fields.code;
    this.hint = fields.hint;
    this.path = fields.path;
    this.constraint = fields.constraint;
    this.retryable = fields.retryable;
  }

  toJSON(): FsErrorFields {
    return {
      code: this.code,
      message: this.message,
      hint: this.hint,
      path: this.path,
      constraint: this.constraint,
      retryable: this.retryable,
    };
  }
}

/** PostgreSQL custom SQLSTATE assigned to each {@link ErrorCode} (0024 §5.1). */
export const PG_SQLSTATE_TO_CODE: Readonly<Record<string, string>> = Object.freeze({
  P0101: "not_found",
  P0102: "already_exists",
  P0103: "conflict",
  P0104: "idempotency_conflict",
  P0105: "unsupported",
  P0106: "unsupported_syntax",
  P0107: "invalid_input",
  P0108: "invalid_path",
  P0109: "wrong_kind",
  P0110: "not_empty",
  P0111: "quota_exceeded",
  P0112: "is_directory",
  P0113: "timeout",
  P0114: "backend",
  P0115: "dialect_mismatch",
  P0116: "schema_missing",
  P0117: "schema_version_too_old",
  P0118: "layout_invalid",
  P0119: "layout_contract_violation",
  P0120: "internal",
});

/** Reverse map used by tests and adapter diagnostics. */
export const CODE_TO_PG_SQLSTATE: Readonly<Record<string, string>> = Object.freeze(
  Object.fromEntries(Object.entries(PG_SQLSTATE_TO_CODE).map(([state, code]) => [code, state])),
);

interface PgLikeError {
  readonly code?: unknown;
  readonly detail?: unknown;
  readonly message?: unknown;
}

function pgErrorShape(error: unknown): PgLikeError {
  if (typeof error === "object" && error !== null) {
    return error as PgLikeError;
  }
  return {};
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function optionalString(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function optionalBoolean(value: unknown): boolean | null {
  return typeof value === "boolean" ? value : null;
}

/** Rebuild an `HoltFsError` from a kernel `DETAIL` JSON payload. */
function decodeDetail(code: string, detail: string | null, cause: unknown): HoltFsError {
  if (detail === null) {
    return malformedDetail(code, cause);
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(detail);
  } catch {
    return malformedDetail(code, cause);
  }
  if (!isRecord(parsed) || typeof parsed.code !== "string" || typeof parsed.message !== "string") {
    return malformedDetail(code, cause);
  }
  return new HoltFsError(
    {
      code: parsed.code,
      message: parsed.message,
      hint: optionalString(parsed.hint),
      path: optionalString(parsed.path),
      constraint: optionalString(parsed.constraint),
      retryable: optionalBoolean(parsed.retryable) ?? false,
    },
    { cause },
  );
}

function malformedDetail(code: string, cause: unknown): HoltFsError {
  return new HoltFsError(
    {
      code,
      message: "the PostgreSQL function kernel returned a malformed error detail",
      hint: null,
      path: null,
      constraint: "kernel_error_detail",
      retryable: false,
    },
    { cause },
  );
}

/**
 * Map a `pg` driver error to a {@link HoltFsError}.
 *
 * Only `SQLSTATE` and the sanitized `DETAIL` JSON are consulted. The raw
 * driver message, `where`, `context`, table names and SQL fragments are never
 * copied into the returned error — they remain available on `cause` for host
 * logging only.
 */
export function mapPgError(op: string, error: unknown): HoltFsError {
  if (error instanceof HoltFsError) {
    return error;
  }
  const driver = pgErrorShape(error);
  const state = typeof driver.code === "string" ? driver.code : null;
  const detail = typeof driver.detail === "string" ? driver.detail : null;
  if (state !== null) {
    const code = PG_SQLSTATE_TO_CODE[state];
    if (code !== undefined) {
      return decodeDetail(code, detail, error);
    }
    if (state === "57014") {
      return new HoltFsError(
        {
          code: "timeout",
          message: `${op}: database query timed out`,
          hint: "narrow the operation or raise the statement timeout",
          path: null,
          constraint: "statement_timeout",
          retryable: true,
        },
        { cause: error },
      );
    }
  }
  return new HoltFsError(
    {
      code: "backend",
      message: `${op}: the database rejected the request`,
      hint: "the failure is sanitized; retry, then inspect host logs if it persists",
      path: null,
      constraint: "backend",
      retryable: true,
    },
    { cause: error },
  );
}

/**
 * Open-time probe mapping: a missing function/schema means the kernel was never
 * installed (fail closed with `schema_missing`), everything else follows
 * {@link mapPgError}.
 */
export function mapKernelProbeError(op: string, error: unknown): HoltFsError {
  if (error instanceof HoltFsError) {
    return error;
  }
  const state = pgErrorShape(error).code;
  if (state === "42883" || state === "3F000" || state === "42P01") {
    return new HoltFsError(
      {
        code: "schema_missing",
        message: `${op}: the PostgreSQL function kernel is not installed in this schema`,
        hint: "run `holtfs migrate up` (or `holtfs kernel emit`) before opening the client",
        path: null,
        constraint: "pg_kernel",
        retryable: false,
      },
      { cause: error },
    );
  }
  return mapPgError(op, error);
}

/** Build an `unsupported` error for a capability refusal. */
export function unsupported(constraint: string, message: string): HoltFsError {
  return new HoltFsError({
    code: "unsupported",
    message,
    hint: "check capabilities() before relying on this operation",
    path: null,
    constraint,
    retryable: false,
  });
}

/** Build an `invalid_input` error. */
export function invalidInput(message: string, constraint: string): HoltFsError {
  return new HoltFsError({
    code: "invalid_input",
    message,
    hint: null,
    path: null,
    constraint,
    retryable: false,
  });
}
