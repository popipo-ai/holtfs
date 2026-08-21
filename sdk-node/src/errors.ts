const NATIVE_ERROR_PREFIX = "HOLTFS_STRUCTURED_ERROR:";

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

export class ClientClosedError extends Error {
  constructor() {
    super("HoltFS client is closing or closed");
    this.name = "ClientClosedError";
  }
}

export function fromNativeError(error: unknown): Error {
  if (!(error instanceof Error)) {
    return new HoltFsError({
      code: "internal",
      message: "native SDK rejected with a non-Error value",
      hint: null,
      path: null,
      constraint: "native_boundary",
      retryable: false,
    });
  }
  const marker = error.message.indexOf(NATIVE_ERROR_PREFIX);
  if (marker < 0) {
    return error;
  }
  const encoded = error.message.slice(marker + NATIVE_ERROR_PREFIX.length);
  try {
    const fields = JSON.parse(encoded) as FsErrorFields;
    if (typeof fields.code !== "string" || typeof fields.message !== "string") {
      throw new TypeError("invalid structured error shape");
    }
    return new HoltFsError(fields, { cause: error });
  } catch (decodeError) {
    return new HoltFsError(
      {
        code: "internal",
        message: "failed to decode native structured error",
        hint: null,
        path: null,
        constraint: "native_boundary",
        retryable: false,
      },
      { cause: decodeError },
    );
  }
}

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
