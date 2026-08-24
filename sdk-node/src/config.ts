import { invalidInput } from "./errors.js";

export interface DatabaseConfig {
  readonly url: string;
  readonly schema?: string;
  readonly poolSize?: number;
  /** DbLayout binding (spec 0014); absent keeps the canonical managed layout. */
  readonly layout?: DatabaseLayout;
}

/** Column mapping for the logical `nodes` table (all fields required). */
export interface NodeColumns {
  readonly id: string;
  readonly workspaceId: string;
  readonly parentId: string;
  readonly name: string;
  readonly kind: string;
  readonly currentRevisionId: string;
  readonly deletedAt: string;
  readonly createdAt: string;
  readonly modifiedAt: string;
}

/** Column mapping for the logical `revisions` table (all fields required). */
export interface RevisionColumns {
  readonly id: string;
  readonly nodeId: string;
  readonly baseRevisionId: string;
  readonly storage: string;
  readonly contentText: string;
  readonly contentKey: string;
  readonly contentHash: string;
  readonly sizeBytes: string;
  readonly mimeType: string;
  readonly status: string;
  readonly actor: string;
  readonly createdAt: string;
}

/** Column mapping for the logical `revision_metadata` table (all fields required). */
export interface MetadataColumns {
  readonly revisionId: string;
  readonly integrityStatus: string;
  readonly contentOwnership: string;
  readonly createdAt: string;
}

/** One physical table binding: qualified `schema.table` + full column mapping. */
export interface TableBinding<C> {
  readonly table: string;
  readonly columns: C;
}

/** The `file_graph` relational closure: three tables bound together (ADR-0011). */
export interface FileGraphBinding {
  readonly nodes: TableBinding<NodeColumns>;
  readonly revisions: TableBinding<RevisionColumns>;
  readonly revisionMetadata: TableBinding<MetadataColumns>;
}

/** DbLayout document; `mode` defaults to `managed`, `contractVersion` to 1. */
export interface DatabaseLayout {
  readonly mode?: "managed" | "bound";
  readonly contractVersion?: number;
  readonly fileGraph?: FileGraphBinding;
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
    }
  | {
      /** Native Aliyun OSS (spec 0015): dual endpoints and optional STS. */
      readonly kind: "oss";
      /** Server-request endpoint; use the internal endpoint inside the VPC. */
      readonly endpoint: string;
      /** Browser-reachable endpoint used only for presigned URLs. */
      readonly presignEndpoint?: string;
      readonly bucket: string;
      readonly accessKeyId: string;
      readonly accessKeySecret: string;
      /** STS token; long-lived processes should prefer environment/role refresh. */
      readonly securityToken?: string;
      /** Physical prefix for HoltFS-managed objects; defaults to `holtfs`. */
      readonly managedPrefix?: string;
      readonly addressingStyle?: "virtual" | "path" | "cname";
      readonly presignAddressingStyle?: "virtual" | "path" | "cname";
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
  databaseLayout: string | null;
  storageKind: string;
  localRoot: string | null;
  s3Endpoint: string | null;
  s3Region: string | null;
  s3Bucket: string | null;
  s3AccessKeyId: string | null;
  s3SecretAccessKey: string | null;
  s3PathStyle: boolean;
  s3Prefix: string;
  ossEndpoint: string | null;
  ossPresignEndpoint: string | null;
  ossBucket: string | null;
  ossAccessKeyId: string | null;
  ossAccessKeySecret: string | null;
  ossSecurityToken: string | null;
  ossManagedPrefix: string;
  ossAddressingStyle: string;
  ossPresignAddressingStyle: string | null;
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
  const layoutJson = encodeLayout(database.layout);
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
    databaseLayout: layoutJson,
    storageKind: storage.kind ?? "memory",
    localRoot: null,
    s3Endpoint: null,
    s3Region: null,
    s3Bucket: null,
    s3AccessKeyId: null,
    s3SecretAccessKey: null,
    s3PathStyle: true,
    s3Prefix: "",
    ossEndpoint: null,
    ossPresignEndpoint: null,
    ossBucket: null,
    ossAccessKeyId: null,
    ossAccessKeySecret: null,
    ossSecurityToken: null,
    ossManagedPrefix: "holtfs",
    ossAddressingStyle: "virtual",
    ossPresignAddressingStyle: null,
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
  } else if (storage.kind === "oss") {
    const required: ReadonlyArray<readonly [string, unknown]> = [
      ["oss_endpoint", storage.endpoint],
      ["oss_bucket", storage.bucket],
      ["oss_access_key_id", storage.accessKeyId],
      ["oss_access_key_secret", storage.accessKeySecret],
    ];
    for (const [constraint, value] of required) {
      if (typeof value !== "string" || value.trim() === "") {
        throw invalidInput("required OSS configuration is empty", constraint);
      }
    }
    const addressingStyle = storage.addressingStyle ?? "virtual";
    ossAddressingStyle(addressingStyle, "oss_addressing_style");
    if (storage.presignAddressingStyle !== undefined) {
      ossAddressingStyle(storage.presignAddressingStyle, "oss_presign_addressing_style");
    }
    optionalString(storage.presignEndpoint, "oss_presign_endpoint");
    optionalString(storage.securityToken, "oss_security_token");
    optionalString(storage.managedPrefix, "oss_managed_prefix");
    native.ossEndpoint = storage.endpoint;
    native.ossPresignEndpoint = storage.presignEndpoint ?? null;
    native.ossBucket = storage.bucket;
    native.ossAccessKeyId = storage.accessKeyId;
    native.ossAccessKeySecret = storage.accessKeySecret;
    native.ossSecurityToken = storage.securityToken ?? null;
    native.ossManagedPrefix = storage.managedPrefix ?? "holtfs";
    native.ossAddressingStyle = addressingStyle;
    native.ossPresignAddressingStyle = storage.presignAddressingStyle ?? null;
  } else {
    throw invalidInput("storage kind must be memory, local, s3, or oss", "storage_kind");
  }
  optionalBoolean(config.migrate, "migrate");
  return { json: JSON.stringify(native), maxFileSize: native.maxFileSize };
}

function ossAddressingStyle(value: string, constraint: string): void {
  if (value !== "virtual" && value !== "path" && value !== "cname") {
    throw invalidInput("OSS addressing style must be virtual, path, or cname", constraint);
  }
}

/** Render the DbLayout JSON document in holtfs-core's serde shape. */
function encodeLayout(layout: DatabaseLayout | undefined): string | null {
  if (layout === undefined || layout === null) {
    return null;
  }
  if (typeof layout !== "object") {
    throw invalidInput("database layout must be an object", "database_layout");
  }
  const mode = layout.mode ?? "managed";
  if (mode !== "managed" && mode !== "bound") {
    throw invalidInput("layout mode must be managed or bound", "database_layout");
  }
  if (mode === "bound" && layout.fileGraph === undefined) {
    throw invalidInput("bound layout requires a complete file_graph binding", "database_layout");
  }
  if (mode === "managed" && layout.fileGraph !== undefined) {
    throw invalidInput("managed layout must not declare file_graph bindings", "database_layout");
  }
  if (layout.contractVersion !== undefined && layout.contractVersion !== 1) {
    throw invalidInput("unsupported layout contract version", "database_layout");
  }
  const document: Record<string, unknown> = {
    mode,
    contract_version: layout.contractVersion ?? 1,
  };
  if (layout.fileGraph !== undefined) {
    const graph = layout.fileGraph;
    document.file_graph = {
      nodes: {
        table: requiredTable(graph.nodes, "nodes"),
        columns: requiredColumns(graph.nodes, "nodes", [
          ["id", "id"],
          ["workspace_id", "workspaceId"],
          ["parent_id", "parentId"],
          ["name", "name"],
          ["kind", "kind"],
          ["current_revision_id", "currentRevisionId"],
          ["deleted_at", "deletedAt"],
          ["created_at", "createdAt"],
          ["modified_at", "modifiedAt"],
        ]),
      },
      revisions: {
        table: requiredTable(graph.revisions, "revisions"),
        columns: requiredColumns(graph.revisions, "revisions", [
          ["id", "id"],
          ["node_id", "nodeId"],
          ["base_revision_id", "baseRevisionId"],
          ["storage", "storage"],
          ["content_text", "contentText"],
          ["content_key", "contentKey"],
          ["content_hash", "contentHash"],
          ["size_bytes", "sizeBytes"],
          ["mime_type", "mimeType"],
          ["status", "status"],
          ["actor", "actor"],
          ["created_at", "createdAt"],
        ]),
      },
      revision_metadata: {
        table: requiredTable(graph.revisionMetadata, "revision_metadata"),
        columns: requiredColumns(graph.revisionMetadata, "revision_metadata", [
          ["revision_id", "revisionId"],
          ["integrity_status", "integrityStatus"],
          ["content_ownership", "contentOwnership"],
          ["created_at", "createdAt"],
        ]),
      },
    };
  }
  return JSON.stringify(document);
}

function requiredTable<C>(binding: TableBinding<C> | undefined, label: string): string {
  if (binding === undefined || typeof binding.table !== "string" || binding.table.trim() === "") {
    throw invalidInput(`layout file_graph.${label}.table must be a non-empty string`, "database_layout");
  }
  return binding.table;
}

function requiredColumns<C>(
  binding: TableBinding<C> | undefined,
  label: string,
  entries: ReadonlyArray<readonly [string, string]>,
): Record<string, string> {
  if (binding === undefined || binding.columns === undefined || binding.columns === null) {
    throw invalidInput(`layout file_graph.${label}.columns is required`, "database_layout");
  }
  const source = binding.columns as unknown as Record<string, unknown>;
  const out: Record<string, string> = {};
  for (const [serdeKey, tsKey] of entries) {
    const value = source[tsKey];
    if (typeof value !== "string" || value.trim() === "") {
      throw invalidInput(`layout file_graph.${label}.columns.${tsKey} must be a non-empty string`, "database_layout");
    }
    out[serdeKey] = value;
  }
  return out;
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
