import { HoltFsError, fromNativeError } from "./errors.js";
import { nativeBuiltinCommandCatalogJson } from "./native.js";
import type { CommandCatalog } from "./types.js";

/** Return the Rust L2 command contract without constructing or opening a client. */
export function builtinCommandCatalog(): CommandCatalog {
  let encoded: string;
  try {
    encoded = nativeBuiltinCommandCatalogJson();
  } catch (error) {
    throw fromNativeError(error);
  }
  try {
    const decoded = JSON.parse(encoded) as unknown;
    if (!isCommandCatalog(decoded)) {
      throw new TypeError("invalid command catalog shape");
    }
    return decoded;
  } catch (error) {
    throw new HoltFsError(
      {
        code: "internal",
        message: "failed to decode native command catalog",
        hint: null,
        path: null,
        constraint: "native_boundary",
        retryable: false,
      },
      { cause: error },
    );
  }
}

function isCommandCatalog(value: unknown): value is CommandCatalog {
  if (typeof value !== "object" || value === null) return false;
  const catalog = value as Partial<CommandCatalog>;
  return (
    typeof catalog.schema_version === "number" &&
    typeof catalog.fingerprint === "string" &&
    catalog.fingerprint.startsWith("sha256:") &&
    catalog.surface_id === "holtfs.shell.rust-l2" &&
    Array.isArray(catalog.commands) &&
    catalog.commands.length > 0
  );
}
