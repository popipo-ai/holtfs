import { invalidInput } from "./errors.js";

export interface DatabaseConfig {
  readonly url: string;
  readonly schema?: string;
  readonly poolSize?: number;
}

export type StorageConfig =
  | { readonly kind?: "memory" }
  | { readonly kind: "local"; readonly root: string }
  | {
      readonly kind: "s3";
      readonly endpoint: string;
      readonly region: string;
      readonly bucket: string;
      readonly accessKeyId: string;
      readonly secretAccessKey: string;
      readonly pathStyle?: boolean;
      readonly prefix?: string;
    };

export interface Limits {
  readonly maxFileSize?: number;
  readonly maxNodesPerWorkspace?: number;
  readonly grepTimeoutMs?: number;
  readonly maxFindResults?: number;
  readonly maxGrepResults?: number;
  readonly maxOutputBytes?: number;
  readonly maxSourceBytes?: number;
  readonly maxPipeStages?: number;
  readonly maxCommandCount?: number;
  readonly operationTimeoutMs?: number;
  readonly stagingTtlMs?: number;
  readonly uploadTtlMs?: number;
  readonly orphanGraceMs?: number;
  readonly gcBatchSize?: number;
}

export interface Config {
  readonly database: DatabaseConfig;
  readonly storage?: StorageConfig;
  readonly inlineThreshold?: number;
  readonly limits?: Limits;
  readonly migrate?: boolean;
}

interface NativeConfig {
  databaseUrl: string;
  databaseSchema: string;
  databasePoolSize: number;
  storageKind: string;
  localRoot: string | null;
  s3Endpoint: string | null;
  s3Region: string | null;
  s3Bucket: string | null;
  s3AccessKeyId: string | null;
  s3SecretAccessKey: string | null;
  s3PathStyle: boolean;
  s3Prefix: string;
  inlineThreshold: number;
  maxFileSize: number;
  maxNodesPerWorkspace: number;
  grepTimeoutNanos: number;
  maxFindResults: number;
  maxGrepResults: number;
  maxOutputBytes: number;
  maxSourceBytes: number;
  maxPipeStages: number;
  maxCommandCount: number;
  operationTimeoutNanos: number;
  stagingTtlNanos: number;
  uploadTtlNanos: number;
  orphanGraceNanos: number;
  gcBatchSize: number;
  migrate: boolean;
}

const DEFAULTS = {
  schema: "holtfs",
  databasePoolSize: 10,
  inlineThreshold: 64 * 1024,
  maxFileSize: 256 * 1024 * 1024,
  maxNodesPerWorkspace: 1_000_000,
  timeoutMs: 30_000,
  maxSearchResults: 10_000,
  maxOutputBytes: 16 * 1024 * 1024,
  maxSourceBytes: 64 * 1024,
  maxPipeStages: 16,
  maxCommandCount: 64,
  stagingTtlMs: 60 * 60 * 1000,
  uploadTtlMs: 15 * 60 * 1000,
  orphanGraceMs: 60 * 60 * 1000,
  gcBatchSize: 256,
} as const;

export function encodeConfig(config: Config): { readonly json: string; readonly maxFileSize: number } {
  if (typeof config !== "object" || config === null) {
    throw invalidInput("configuration must be an object", "sdk_config");
  }
  if (typeof config.database !== "object" || config.database === null) {
    throw invalidInput("database configuration must be an object", "database");
  }
  const database = config.database;
  if (typeof database.url !== "string" || database.url.trim() === "") {
    throw invalidInput("database URL must not be empty", "database_url");
  }
  optionalString(database.schema, "database_schema");
  if (config.storage !== undefined && (typeof config.storage !== "object" || config.storage === null)) {
    throw invalidInput("storage configuration must be an object", "storage");
  }
  if (config.limits !== undefined && (typeof config.limits !== "object" || config.limits === null)) {
    throw invalidInput("limits configuration must be an object", "limits");
  }
  const storage = config.storage ?? { kind: "memory" as const };
  const limits = config.limits ?? {};
  const native: NativeConfig = {
    databaseUrl: database.url,
    databaseSchema: database.schema ?? DEFAULTS.schema,
    databasePoolSize: positiveInteger(database.poolSize ?? DEFAULTS.databasePoolSize, "database_pool_size"),
    storageKind: storage.kind ?? "memory",
    localRoot: null,
    s3Endpoint: null,
    s3Region: null,
    s3Bucket: null,
    s3AccessKeyId: null,
    s3SecretAccessKey: null,
    s3PathStyle: true,
    s3Prefix: "",
    inlineThreshold: positiveInteger(config.inlineThreshold ?? DEFAULTS.inlineThreshold, "inline_threshold"),
    maxFileSize: positiveInteger(limits.maxFileSize ?? DEFAULTS.maxFileSize, "max_file_size"),
    maxNodesPerWorkspace: positiveInteger(limits.maxNodesPerWorkspace ?? DEFAULTS.maxNodesPerWorkspace, "max_nodes_per_workspace"),
    grepTimeoutNanos: millisecondsToNanos(limits.grepTimeoutMs ?? DEFAULTS.timeoutMs, "grep_timeout"),
    maxFindResults: positiveInteger(limits.maxFindResults ?? DEFAULTS.maxSearchResults, "max_find_results"),
    maxGrepResults: positiveInteger(limits.maxGrepResults ?? DEFAULTS.maxSearchResults, "max_grep_results"),
    maxOutputBytes: positiveInteger(limits.maxOutputBytes ?? DEFAULTS.maxOutputBytes, "max_output_bytes"),
    maxSourceBytes: positiveInteger(limits.maxSourceBytes ?? DEFAULTS.maxSourceBytes, "max_source_bytes"),
    maxPipeStages: positiveInteger(limits.maxPipeStages ?? DEFAULTS.maxPipeStages, "max_pipe_stages"),
    maxCommandCount: positiveInteger(limits.maxCommandCount ?? DEFAULTS.maxCommandCount, "max_command_count"),
    operationTimeoutNanos: millisecondsToNanos(limits.operationTimeoutMs ?? DEFAULTS.timeoutMs, "operation_timeout"),
    stagingTtlNanos: millisecondsToNanos(limits.stagingTtlMs ?? DEFAULTS.stagingTtlMs, "staging_ttl"),
    uploadTtlNanos: millisecondsToNanos(limits.uploadTtlMs ?? DEFAULTS.uploadTtlMs, "upload_ttl"),
    orphanGraceNanos: millisecondsToNanos(limits.orphanGraceMs ?? DEFAULTS.orphanGraceMs, "orphan_grace"),
    gcBatchSize: positiveInteger(limits.gcBatchSize ?? DEFAULTS.gcBatchSize, "gc_batch_size"),
    migrate: config.migrate ?? false,
  };

  if (storage.kind === undefined || storage.kind === "memory") {
    // The memory discriminator is optional for ergonomic test configuration.
  } else if (storage.kind === "local") {
    if (typeof storage.root !== "string" || storage.root.trim() === "") {
      throw invalidInput("local storage root must not be empty", "local_root");
    }
    native.localRoot = storage.root;
  } else if (storage.kind === "s3") {
    const required: ReadonlyArray<readonly [string, unknown]> = [
      ["s3_endpoint", storage.endpoint],
      ["s3_region", storage.region],
      ["s3_bucket", storage.bucket],
      ["s3_access_key_id", storage.accessKeyId],
      ["s3_secret_access_key", storage.secretAccessKey],
    ];
    for (const [constraint, value] of required) {
      if (typeof value !== "string" || value.trim() === "") {
        throw invalidInput("required S3 configuration is empty", constraint);
      }
    }
    optionalBoolean(storage.pathStyle, "s3_path_style");
    optionalString(storage.prefix, "s3_prefix");
    native.s3Endpoint = storage.endpoint;
    native.s3Region = storage.region;
    native.s3Bucket = storage.bucket;
    native.s3AccessKeyId = storage.accessKeyId;
    native.s3SecretAccessKey = storage.secretAccessKey;
    native.s3PathStyle = storage.pathStyle ?? true;
    native.s3Prefix = storage.prefix ?? "";
  } else {
    throw invalidInput("storage kind must be memory, local, or s3", "storage_kind");
  }
  optionalBoolean(config.migrate, "migrate");
  return { json: JSON.stringify(native), maxFileSize: native.maxFileSize };
}

export function millisecondsToNanos(value: number, constraint: string): number {
  const milliseconds = positiveInteger(value, constraint);
  const nanos = milliseconds * 1_000_000;
  if (!Number.isSafeInteger(nanos)) {
    throw invalidInput(`${constraint} exceeds the JavaScript nanosecond transport range`, constraint);
  }
  return nanos;
}

export function positiveInteger(value: number, constraint: string): number {
  if (!Number.isSafeInteger(value) || value <= 0) {
    throw invalidInput(`${constraint} must be a positive safe integer`, constraint);
  }
  return value;
}

function optionalString(value: unknown, constraint: string): void {
  if (value !== undefined && typeof value !== "string") {
    throw invalidInput(`${constraint} must be a string`, constraint);
  }
}

function optionalBoolean(value: unknown, constraint: string): void {
  if (value !== undefined && typeof value !== "boolean") {
    throw invalidInput(`${constraint} must be a boolean`, constraint);
  }
}
