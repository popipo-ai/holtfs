/** Boundary validation (AGENTS.md: validate at the boundary, reject don't sanitize). */

import { HoltFsError } from "./errors.js";
import type { ContentOwnership, ObjectLocator } from "./types.js";

/** Maximum UTF-8 byte length of a single path segment. */
export const MAX_SEGMENT_BYTES = 255;

const CONTROL_CHARS = /\p{Cc}/u;
const SCHEMA_IDENT = /^[A-Za-z_][A-Za-z0-9_]*$/;
const UUID = /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;

function rejectPath(input: string, message: string, hint: string): HoltFsError {
  return new HoltFsError({
    code: "invalid_path",
    message,
    hint,
    path: input === "" ? "<empty>" : input,
    constraint: "workspace_path",
    retryable: false,
  });
}

/**
 * Validate and return a canonical absolute workspace path.
 *
 * Rejects relative paths, empty paths, `.`/`..` segments, empty segments,
 * trailing slashes (except the root), NUL and every Unicode `Cc` control
 * character, and segments longer than 255 UTF-8 bytes.
 */
export function validateWorkspacePath(input: string): string {
  if (typeof input !== "string") {
    throw rejectPath("", "path must be a string", "pass an absolute workspace path");
  }
  if (input === "") {
    throw rejectPath(input, "path is empty", "use `/` for the workspace root");
  }
  if (!input.startsWith("/")) {
    throw rejectPath(input, "path is relative", "paths must start with `/`");
  }
  if (CONTROL_CHARS.test(input)) {
    throw rejectPath(
      input,
      "path contains a control character",
      "remove the control character; control characters are rejected, not escaped",
    );
  }
  if (input.length > 1 && input.endsWith("/")) {
    throw rejectPath(input, "path has a trailing `/`", "drop the trailing slash");
  }
  if (input !== "/") {
    const segments = input.split("/").slice(1);
    for (const segment of segments) {
      if (segment === "") {
        throw rejectPath(
          input,
          "path contains an empty segment",
          "remove duplicate `/` separators",
        );
      }
      if (segment === "." || segment === "..") {
        throw rejectPath(
          input,
          "path contains `.` or `..`",
          "resolve `.` and `..` before calling; they are rejected, not normalized",
        );
      }
      if (Buffer.byteLength(segment, "utf8") > MAX_SEGMENT_BYTES) {
        throw rejectPath(
          input,
          `segment exceeds ${MAX_SEGMENT_BYTES} bytes`,
          "shorten the file or directory name",
        );
      }
    }
  }
  return input;
}

/** Validate a UUID-shaped identifier before it reaches PostgreSQL. */
export function validateUuid(value: string, constraint = "uuid"): string {
  if (typeof value !== "string" || !UUID.test(value)) {
    throw new HoltFsError({
      code: "invalid_input",
      message: `invalid UUID: ${String(value)}`,
      hint: "pass a canonical UUID string, e.g. 0198c511-4328-7a41-8ea2-cb554956d245",
      path: null,
      constraint,
      retryable: false,
    });
  }
  return value;
}

/** Validate an actor identity: non-empty and free of control characters. */
export function validateActor(actor: string): string {
  if (typeof actor !== "string" || actor.length === 0) {
    throw new HoltFsError({
      code: "invalid_input",
      message: "actor must be a non-empty string",
      hint: "pass an actor such as `agent:<session>/<turn>`",
      path: null,
      constraint: "actor",
      retryable: false,
    });
  }
  if (CONTROL_CHARS.test(actor)) {
    throw new HoltFsError({
      code: "invalid_input",
      message: "actor contains a control character",
      hint: "remove control characters from the actor identity",
      path: null,
      constraint: "actor",
      retryable: false,
    });
  }
  return actor;
}

/** Validate a PostgreSQL schema/role identifier (unquoted grammar). */
export function validateSchemaName(schema: string): string {
  if (typeof schema !== "string" || !SCHEMA_IDENT.test(schema)) {
    throw new HoltFsError({
      code: "invalid_input",
      message: `invalid PostgreSQL identifier: ${String(schema)}`,
      hint: "use characters matching [A-Za-z_][A-Za-z0-9_]*",
      path: null,
      constraint: "pg_identifier",
      retryable: false,
    });
  }
  return schema;
}

/** Quote a validated PostgreSQL identifier. */
export function quotePgIdent(ident: string): string {
  validateSchemaName(ident);
  return `"${ident}"`;
}

/** Validate a logical or borrowed object key. */
export function validateObjectKey(key: string, constraint = "object_key"): string {
  if (typeof key !== "string" || key.length === 0) {
    throw new HoltFsError({
      code: "invalid_path",
      message: "object key must be a non-empty string",
      hint: "pass a relative object key without a leading slash",
      path: null,
      constraint,
      retryable: false,
    });
  }
  if (key.startsWith("/") || key.includes("\u0000") || CONTROL_CHARS.test(key)) {
    throw new HoltFsError({
      code: "invalid_path",
      message: "object key is not a canonical relative key",
      hint: "use a relative key with no leading slash, NUL, or control characters",
      path: null,
      constraint,
      retryable: false,
    });
  }
  for (const segment of key.split("/")) {
    if (segment === "" || segment === "." || segment === "..") {
      throw new HoltFsError({
        code: "invalid_path",
        message: "object key contains an empty, `.` or `..` segment",
        hint: "remove empty/`.`/`..` segments from the key",
        path: null,
        constraint,
        retryable: false,
      });
    }
  }
  return key;
}

/** Reserved managed prefixes that must never be adopted as borrowed content. */
const RESERVED_PREFIXES = ["content/", "staging/"] as const;

/** Validate an adopt key: a canonical key outside the reserved managed prefixes. */
export function validateAdoptedObjectKey(key: string): string {
  validateObjectKey(key, "adopted_object_key");
  for (const prefix of RESERVED_PREFIXES) {
    if (key === prefix.slice(0, -1) || key.startsWith(prefix)) {
      throw new HoltFsError({
        code: "invalid_input",
        message: `reserved managed prefix cannot be adopted: ${prefix}`,
        hint: "adopt only host-owned objects outside `content/` and `staging/`",
        path: null,
        constraint: "adopted_object_key",
        retryable: false,
      });
    }
  }
  return key;
}

/** Validate a locator supplied to a storage backend. */
export function validateObjectLocator(locator: ObjectLocator): ObjectLocator {
  if (locator.kind === "managed") {
    validateObjectKey(locator.logicalKey, "object_locator");
  } else {
    validateObjectKey(locator.objectKey, "object_locator");
  }
  return locator;
}

/** Validate a basename glob used by `find`. */
export function validateNameGlob(glob: string): string {
  if (typeof glob !== "string" || glob.length === 0 || glob.includes("/") || CONTROL_CHARS.test(glob)) {
    throw new HoltFsError({
      code: "invalid_input",
      message: "invalid basename glob",
      hint: "use a non-empty find pattern without `/` or control characters",
      path: null,
      constraint: "name_glob",
      retryable: false,
    });
  }
  return glob;
}

/** Validate a `grep` pattern: non-empty and free of control characters. */
export function validateGrepPattern(pattern: string): string {
  if (typeof pattern !== "string" || pattern.length === 0 || CONTROL_CHARS.test(pattern)) {
    throw new HoltFsError({
      code: "invalid_input",
      message: "invalid grep pattern",
      hint: "pass a non-empty pattern without control characters",
      path: null,
      constraint: "grep_pattern",
      retryable: false,
    });
  }
  return pattern;
}

/** Rebuild a locator from a stored content key and its ownership. */
export function locatorForContent(
  contentKey: string,
  ownership: ContentOwnership,
): ObjectLocator {
  return ownership === "managed"
    ? { kind: "managed", logicalKey: contentKey }
    : { kind: "borrowed", objectKey: contentKey };
}

/** Parent path of a validated, non-root path (`/` for top-level entries). */
export function parentPath(path: string): string {
  const index = path.lastIndexOf("/");
  return index <= 0 ? "/" : path.slice(0, index);
}

/** Basename of a validated, non-root path. */
export function baseName(path: string): string {
  const index = path.lastIndexOf("/");
  return path.slice(index + 1);
}

/** Join a parent path and a validated segment. */
export function joinPath(parent: string, segment: string): string {
  return parent === "/" ? `/${segment}` : `${parent}/${segment}`;
}
