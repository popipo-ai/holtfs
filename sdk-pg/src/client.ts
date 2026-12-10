/** L1 semantic client over the HoltFS PostgreSQL function kernel. */

import { createHash, randomUUID } from "node:crypto";

import { HoltFsError, invalidInput, mapKernelProbeError, mapPgError, unsupported } from "./errors.js";
import {
  type PgExecutor,
  SavepointCounter,
  drizzleExecutor,
  runInSavepoint,
  transactionExecutor,
} from "./executor.js";
import type {
  AdoptPolicy,
  Capabilities,
  ConflictPolicy,
  ContentOwnership,
  CurrentContent,
  GrepHit,
  Node,
  NodeEntry,
  NodeStat,
  ObjectLocator,
  OpEntry,
  Revision,
  RevisionContent,
  Savepoint,
  StagedCommit,
  StagedOpRecord,
  StagedOperation,
  StagingSessionInfo,
  StoredUploadResult,
  UndoReport,
  UploadRequest,
  UploadTicket,
} from "./types.js";
import {
  baseName,
  joinPath,
  locatorForContent,
  parentPath,
  quotePgIdent,
  validateActor,
  validateAdoptedObjectKey,
  validateGrepPattern,
  validateNameGlob,
  validateSchemaName,
  validateUuid,
  validateWorkspacePath,
} from "./validate.js";
import { MemoryStorage, type StorageBackend } from "./storage.js";

/** Runtime limits mirrored from `holtfs_core::Limits` defaults. */
export interface LimitsOptions {
  readonly maxFileSize?: number;
  readonly maxNodesPerWorkspace?: number;
  readonly maxFindResults?: number;
  readonly maxGrepResults?: number;
  readonly maxOutputBytes?: number;
}

interface ResolvedLimits {
  readonly maxFileSize: number;
  readonly maxNodesPerWorkspace: number;
  readonly maxFindResults: number;
  readonly maxGrepResults: number;
  readonly maxOutputBytes: number;
}

/** Options accepted by {@link HoltFsPgClient.open}. */
export interface HoltFsPgClientOptions {
  readonly executor: PgExecutor;
  readonly workspaceId: string;
  readonly actor: string;
  readonly schema?: string;
  readonly storage?: StorageBackend;
  readonly inlineThreshold?: number;
  readonly limits?: LimitsOptions;
}

/** Per-write options (CAS base, MIME type, idempotency key). */
export interface WriteOptions {
  readonly baseRevisionId?: string;
  readonly mimeType?: string;
  readonly idempotencyKey?: string;
}

/** Options for `find` / `grep` / `log`. */
export interface SearchOptions {
  readonly limit?: number;
}

export interface LogOptions {
  readonly limit?: number;
}

export interface UndoToOptions {
  readonly onConflict?: ConflictPolicy;
  readonly idempotencyKey?: string;
}

export interface UploadOptions {
  readonly expectedSha256: string;
  readonly expectedSize: number;
  readonly mimeType: string;
  readonly ttlMs: number;
  readonly baseRevisionId?: string;
  readonly idempotencyKey?: string;
}

export interface GcOptions {
  readonly gracePeriodMs: number;
  readonly batchSize: number;
  readonly dryRun?: boolean;
}

export interface FileContent {
  readonly data: Buffer;
  readonly mimeType: string;
  readonly inline: boolean;
}

export interface GcFailure {
  readonly key: string;
  readonly error: unknown;
}

export interface GcReport {
  readonly scanned_objects: number;
  readonly eligible_objects: number;
  readonly protected_objects: number;
  readonly deleted_keys: readonly string[];
  readonly would_delete_keys: readonly string[];
  readonly failures: readonly GcFailure[];
}

interface PreparedRevision {
  readonly base_revision_id: string | null;
  readonly content: RevisionContent;
  readonly content_hash: string;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly integrity_status: "verified" | "declared";
  readonly content_ownership: ContentOwnership;
  readonly status: "committed";
  readonly operation: "write";
}

type WriteTarget =
  | { readonly kind: "existing"; readonly node: Node }
  | { readonly kind: "new"; readonly parent: string | null; readonly name: string };

/** Internal staging operations consumed by {@link StagingSession}. */
export interface StagingOps {
  stagingWrite(
    sessionId: string,
    path: string,
    data: Uint8Array,
    options: WriteOptions,
  ): Promise<StagedOpRecord>;
  stagingEdit(
    sessionId: string,
    path: string,
    oldText: string,
    newText: string,
    options: WriteOptions,
  ): Promise<StagedOpRecord>;
  stagingMkdir(sessionId: string, path: string, parents: boolean): Promise<StagedOpRecord>;
  stagingMove(sessionId: string, source: string, destination: string): Promise<StagedOpRecord>;
  stagingRemove(sessionId: string, path: string, recursive: boolean): Promise<StagedOpRecord>;
  stagingRestore(sessionId: string, path: string): Promise<StagedOpRecord>;
  stagingInfo(sessionId: string): Promise<StagingSessionInfo>;
  stagingCommit(sessionId: string, options: WriteOptions): Promise<StagedCommit>;
  stagingAbort(sessionId: string): Promise<void>;
}

const NIL_UUID = "00000000-0000-0000-0000-000000000000";
const MAX_REFERENCE_KEY_BATCH = 256;
const OBJECT_LEASE_MS = 10 * 60 * 1000;

function sha256Hex(data: Uint8Array): string {
  return createHash("sha256").update(data).digest("hex");
}

function nowIso(): string {
  return new Date().toISOString();
}

function guessMime(path: string): string {
  const name = baseName(path).toLowerCase();
  if (name.endsWith(".md") || name.endsWith(".markdown")) return "text/markdown";
  if (name.endsWith(".json")) return "application/json";
  if (name.endsWith(".xml")) return "application/xml";
  if (name.endsWith(".html") || name.endsWith(".htm")) return "text/html";
  if (name.endsWith(".css")) return "text/css";
  if (name.endsWith(".js") || name.endsWith(".mjs")) return "text/javascript";
  if (name.endsWith(".ts")) return "text/typescript";
  if (name.endsWith(".csv")) return "text/csv";
  if (name.endsWith(".txt") || name.endsWith(".log")) return "text/plain";
  return "application/octet-stream";
}

function isTextMime(mime: string): boolean {
  return mime.startsWith("text/") || mime === "application/json" || mime === "application/xml";
}

function revisionFingerprint(revision: PreparedRevision): string {
  return JSON.stringify({
    base: revision.base_revision_id,
    hash: revision.content_hash,
    integrity: revision.integrity_status,
    mime: revision.mime_type,
    operation: revision.operation,
    ownership: revision.content_ownership,
    size: revision.size_bytes,
    status: revision.status,
    storage: revision.content.storage,
  });
}

function writeAtPathFingerprint(path: string, revision: PreparedRevision, workspace: string): string {
  return JSON.stringify({
    operation: "write_at_path",
    path,
    revision: revisionFingerprint(revision),
    workspace,
  });
}

function editFingerprint(
  path: string,
  oldText: string,
  newText: string,
  workspace: string,
): string {
  return JSON.stringify({
    new: newText,
    old: oldText,
    operation: "edit",
    path,
    workspace,
  });
}

function operationContext(
  actor: string,
  idempotencyKey?: string,
  semanticFingerprint?: string,
): Record<string, string> {
  const context: Record<string, string> = { actor };
  if (idempotencyKey !== undefined) {
    context["idempotency_key"] = idempotencyKey;
  }
  if (semanticFingerprint !== undefined) {
    context["semantic_fingerprint"] = semanticFingerprint;
  }
  return context;
}

function internalError(message: string): HoltFsError {
  return new HoltFsError({
    code: "internal",
    message,
    hint: null,
    path: null,
    constraint: "kernel_response",
    retryable: false,
  });
}

function notFound(path: string): HoltFsError {
  return new HoltFsError({
    code: "not_found",
    message: `path not found: ${path}`,
    hint: "list the parent directory, then retry with the correct path",
    path,
    constraint: "workspace_path",
    retryable: false,
  });
}

function asExecutor(
  value: unknown,
  sqlRaw?: (text: string) => unknown,
): PgExecutor {
  if (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { query?: unknown }).query === "function"
  ) {
    return transactionExecutor(
      value as {
        query<R = Record<string, unknown>>(
          text: string,
          values?: readonly unknown[],
        ): Promise<{ rows: readonly R[] }>;
      },
    );
  }
  return drizzleExecutor(value, sqlRaw, { hostTransaction: true });
}

/** The L1 semantic client. */
export class HoltFsPgClient implements StagingOps {
  readonly #executor: PgExecutor;
  readonly #counter: SavepointCounter;
  readonly #workspace: string;
  readonly #actor: string;
  readonly #schemaName: string;
  readonly #schemaQ: string;
  readonly #storage: StorageBackend;
  readonly #inlineThreshold: number;
  readonly #limits: ResolvedLimits;
  readonly #capabilities: Capabilities;
  readonly #ownedStaging = new Set<string>();

  private constructor(
    executor: PgExecutor,
    counter: SavepointCounter,
    workspace: string,
    actor: string,
    schemaName: string,
    storage: StorageBackend,
    inlineThreshold: number,
    limits: ResolvedLimits,
    capabilities: Capabilities,
  ) {
    this.#executor = executor;
    this.#counter = counter;
    this.#workspace = workspace;
    this.#actor = actor;
    this.#schemaName = schemaName;
    this.#schemaQ = quotePgIdent(schemaName);
    this.#storage = storage;
    this.#inlineThreshold = inlineThreshold;
    this.#limits = limits;
    this.#capabilities = capabilities;
  }

  /** Open a client, performing the read-only `capabilities()` handshake. */
  static async open(options: HoltFsPgClientOptions): Promise<HoltFsPgClient> {
    const workspace = validateUuid(options.workspaceId, "workspace_id");
    const actor = validateActor(options.actor);
    const schemaName = validateSchemaName(options.schema ?? "holtfs");
    const storage = options.storage ?? new MemoryStorage();
    const inlineThreshold = options.inlineThreshold ?? 65536;
    if (!Number.isInteger(inlineThreshold) || inlineThreshold < 0) {
      throw invalidInput("inlineThreshold must be a non-negative integer", "inline_threshold");
    }
    const limits = resolveLimits(options.limits);
    const client = new HoltFsPgClient(
      options.executor,
      new SavepointCounter(),
      workspace,
      actor,
      schemaName,
      storage,
      inlineThreshold,
      limits,
      placeholderCapabilities(storage),
    );
    const capabilities = await client.#handshake();
    return new HoltFsPgClient(
      options.executor,
      client.#counter,
      workspace,
      actor,
      schemaName,
      storage,
      inlineThreshold,
      limits,
      capabilities,
    );
  }

  /** Kernel and storage capabilities discovered at open. */
  capabilities(): Capabilities {
    return this.#capabilities;
  }

  /** Workspace identifier bound to this client. */
  workspaceId(): string {
    return this.#workspace;
  }

  /** Actor identity written by every mutation. */
  actor(): string {
    return this.#actor;
  }

  /**
   * Bind a host transaction. Every kernel call on the returned client runs
   * inside `SAVEPOINT holtfs_op_<seq>` so a kernel error never poisons the host
   * transaction.
   */
  withTx(tx: unknown, sqlRaw?: (text: string) => unknown): HoltFsPgClient {
    return new HoltFsPgClient(
      asExecutor(tx, sqlRaw),
      this.#counter,
      this.#workspace,
      this.#actor,
      this.#schemaName,
      this.#storage,
      this.#inlineThreshold,
      this.#limits,
      this.#capabilities,
    );
  }

  // ------------------------------------------------------------------
  // Reads
  // ------------------------------------------------------------------

  async stat(path: string): Promise<NodeStat> {
    const normalized = validateWorkspacePath(path);
    if (normalized === "/") {
      throw new HoltFsError({
        code: "invalid_path",
        message: "the workspace root has no node; list it instead",
        hint: "call list(`/`) to enumerate root children",
        path: normalized,
        constraint: "workspace_path",
        retryable: false,
      });
    }
    const node = await this.#resolveNode(normalized);
    if (node.kind === "directory") {
      return {
        node,
        path: normalized,
        size_bytes: 0,
        mime_type: "",
        current_revision_id: null,
        integrity_status: null,
        content_ownership: null,
      };
    }
    const current = await this.#readCurrent(node.id);
    const snapshot = contentFacts(current);
    return {
      node,
      path: normalized,
      size_bytes: snapshot.size_bytes,
      mime_type: snapshot.mime_type,
      current_revision_id:
        current.versioning === "versioned" ? current.id : null,
      integrity_status: snapshot.integrity_status,
      content_ownership: snapshot.content_ownership,
    };
  }

  async list(path = "/"): Promise<readonly NodeEntry[]> {
    const normalized = validateWorkspacePath(path);
    let parent: string | null = null;
    if (normalized !== "/") {
      const node = await this.#resolveNode(normalized);
      if (node.kind !== "directory") {
        throw wrongKind(`${normalized} is not a directory`);
      }
      parent = node.id;
    }
    const entries = await this.#json<readonly NodeEntry[]>(
      "list_children",
      "op_list_children",
      "$1, $2",
      [this.#workspace, parent],
    );
    return entries;
  }

  async read(path: string): Promise<FileContent> {
    const normalized = validateWorkspacePath(path);
    if (normalized === "/") {
      throw new HoltFsError({
        code: "is_directory",
        message: "the workspace root is a directory",
        hint: "use list(`/`) instead of read",
        path: normalized,
        constraint: "node_kind",
        retryable: false,
      });
    }
    const node = await this.#resolveNode(normalized);
    return this.#readNode(node);
  }

  async #readNode(node: Node): Promise<FileContent> {
    if (node.kind !== "file") {
      throw new HoltFsError({
        code: "is_directory",
        message: `${node.name} is a directory`,
        hint: "use list() instead of read()",
        path: null,
        constraint: "node_kind",
        retryable: false,
      });
    }
    const current = await this.#readCurrent(node.id);
    return this.#materializeContent(current);
  }

  async #materializeContent(current: CurrentContent): Promise<FileContent> {
    const { content, mime_type, content_ownership } = contentFacts(current);
    if (content.storage === "inline") {
      return { data: Buffer.from(content.text, "utf8"), mimeType: mime_type, inline: true };
    }
    if (!this.#storage.capabilities().get) {
      throw unsupported("storage_get", "this storage backend cannot read objects");
    }
    const data = await this.#storage.get(
      locatorForContent(content.content_key, content_ownership),
    );
    return { data: Buffer.from(data), mimeType: mime_type, inline: false };
  }

  async find(under?: string, glob = "*", options: SearchOptions = {}): Promise<readonly NodeEntry[]> {
    const path = validateWorkspacePath(under ?? "/");
    const pattern = validateNameGlob(glob);
    const limit = positiveLimit(options.limit ?? this.#limits.maxFindResults, "max_find_results");
    let parent: string | null = null;
    if (path !== "/") {
      parent = (await this.#resolveNode(path)).id;
    }
    return this.#json<readonly NodeEntry[]>("find", "op_find", "$1, $2, $3, $4", [
      this.#workspace,
      parent,
      pattern,
      limit,
    ]);
  }

  async grep(
    pattern: string,
    under?: string,
    options: SearchOptions & { readonly ignoreCase?: boolean } = {},
  ): Promise<readonly GrepHit[]> {
    const needle = validateGrepPattern(pattern);
    const path = validateWorkspacePath(under ?? "/");
    const limit = positiveLimit(options.limit ?? this.#limits.maxGrepResults, "max_grep_results");
    let parent: string | null = null;
    if (path !== "/") {
      parent = (await this.#resolveNode(path)).id;
    }
    return this.#json<readonly GrepHit[]>("grep", "op_grep", "$1, $2, $3, $4, $5, $6", [
      this.#workspace,
      parent,
      needle,
      options.ignoreCase ?? false,
      limit,
      this.#limits.maxOutputBytes,
    ]);
  }

  async log(path?: string, options: LogOptions = {}): Promise<readonly OpEntry[]> {
    const limit = positiveLimit(options.limit ?? 100, "log_limit");
    const filter: Record<string, unknown> = { limit };
    if (path !== undefined) {
      const node = await this.#resolveNode(validateWorkspacePath(path));
      filter["node_id"] = node.id;
    }
    return this.#json<readonly OpEntry[]>("query_ops", "op_query_ops", "$1, $2::jsonb", [
      this.#workspace,
      filter,
    ]);
  }

  async readRevision(revisionId: string): Promise<Revision> {
    if (this.#capabilities.revision_chain === "current_only") {
      throw unsupported(
        "revision_chain",
        "readRevision is not available: this workspace has no revision chain",
      );
    }
    validateUuid(revisionId, "revision_id");
    const revision = await this.#json<Revision>(
      "read_revision",
      "op_read_revision",
      "$1",
      [revisionId],
    );
    // The kernel function is keyed only by revision id; enforce workspace
    // ownership here so a leaked UUID cannot read another workspace's history.
    await this.#assertNodeInWorkspace(revision.node_id);
    return revision;
  }

  /** Materialize one revision's bytes (inline text or external object). */
  async readRevisionContent(revisionId: string): Promise<Buffer> {
    const revision = await this.readRevision(revisionId);
    if (revision.content.storage === "inline") {
      return Buffer.from(revision.content.text, "utf8");
    }
    if (!this.#storage.capabilities().get) {
      throw unsupported("storage_get", "this storage backend cannot read objects");
    }
    const data = await this.#storage.get(
      locatorForContent(revision.content.content_key, revision.content_ownership),
    );
    return Buffer.from(data);
  }

  // ------------------------------------------------------------------
  // Writes
  // ------------------------------------------------------------------

  async write(path: string, data: Uint8Array, options: WriteOptions = {}): Promise<Node> {
    const normalized = validateWorkspacePath(path);
    if (normalized === "/") {
      throw new HoltFsError({
        code: "invalid_path",
        message: "the workspace root cannot be written as a file",
        hint: "write below a directory, e.g. `/notes/a.md`",
        path: normalized,
        constraint: "workspace_path",
        retryable: false,
      });
    }
    if (options.baseRevisionId !== undefined) {
      validateUuid(options.baseRevisionId, "base_revision_id");
    }
    this.#rejectCurrentOnlyBase(options.baseRevisionId, "write");
    const revision = this.#prepareRevision(normalized, data, options);
    const key = options.idempotencyKey;
    const semantic = key === undefined
      ? undefined
      : writeAtPathFingerprint(normalized, revision, this.#workspace);
    if (this.#capabilities.revision_chain === "current_only" && key !== undefined) {
      const replayed = await this.#lookupWriteResult(key, semantic ?? "");
      if (replayed !== null) {
        return replayed;
      }
    }
    const target = await this.#resolveWriteTarget(normalized);
    return this.#applyRevision(target, revision, data, key, semantic);
  }

  async edit(
    path: string,
    oldText: string,
    newText: string,
    options: WriteOptions = {},
  ): Promise<Node> {
    const normalized = validateWorkspacePath(path);
    if (oldText.length === 0) {
      throw invalidInput("edit pattern must not be empty", "edit_pattern");
    }
    if (options.baseRevisionId !== undefined) {
      validateUuid(options.baseRevisionId, "base_revision_id");
    }
    this.#rejectCurrentOnlyBase(options.baseRevisionId, "edit");
    const node = await this.#resolveNode(normalized);
    if (node.kind !== "file") {
      throw new HoltFsError({
        code: "wrong_kind",
        message: `${normalized} is not a file`,
        hint: "edit only files",
        path: normalized,
        constraint: "node_kind",
        retryable: false,
      });
    }
    const current = await this.#readCurrent(node.id);
    const facts = contentFacts(current);
    if (facts.content.storage === "inline") {
      const semantic = options.idempotencyKey === undefined
        ? undefined
        : editFingerprint(normalized, oldText, newText, this.#workspace);
      if (options.idempotencyKey !== undefined && semantic !== undefined) {
        const replay = await this.#replayEdit(options.idempotencyKey, semantic, normalized);
        if (replay !== null) {
          return replay;
        }
      }
      const context = operationContext(this.#actor, options.idempotencyKey, semantic);
      const base =
        options.baseRevisionId ??
        (this.#capabilities.revision_chain === "full"
          ? node.current_revision_id
          : null);
      const result = await this.#json<
        (Revision & { versioning: "versioned" }) | (Node & { versioning: "unversioned" })
      >("edit", "op_edit_text", "$1, $2, $3, $4, $5::jsonb, $6", [
        node.id,
        oldText,
        newText,
        base,
        context,
        this.#limits.maxFileSize,
      ]);
      return result.versioning === "unversioned"
        ? (result as Node)
        : { ...node, current_revision_id: (result as Revision).id };
    }
    const content = await this.#materializeContent(current);
    const text = decodeUtf8(content.data, normalized);
    const matches = countOccurrences(text, oldText);
    if (matches === 0) {
      throw notFound(normalized);
    }
    if (matches > 1) {
      throw new HoltFsError({
        code: "conflict",
        message: `pattern is not unique in ${normalized} (${matches} matches)`,
        hint: "include more surrounding context to disambiguate",
        path: normalized,
        constraint: "edit_pattern",
        retryable: false,
      });
    }
    const updated = text.replace(oldText, newText);
    const base =
      options.baseRevisionId ??
      (current.versioning === "versioned" ? current.id : null);
    const writeOptions: WriteOptions = {
      mimeType: content.mimeType,
      ...(base === null ? {} : { baseRevisionId: base }),
      ...(options.idempotencyKey === undefined
        ? {}
        : { idempotencyKey: options.idempotencyKey }),
    };
    return this.write(normalized, Buffer.from(updated, "utf8"), writeOptions);
  }

  async mkdir(path: string, parents = false, options: WriteOptions = {}): Promise<Node> {
    const normalized = validateWorkspacePath(path);
    if (normalized === "/") {
      throw new HoltFsError({
        code: "invalid_path",
        message: "the workspace root already exists implicitly",
        hint: "create a directory below `/`",
        path: normalized,
        constraint: "workspace_path",
        retryable: false,
      });
    }
    const segments = normalized.split("/").slice(1);
    let parentId: string | null = null;
    let currentPath = "/";
    let lastNode: Node | null = null;
    for (let index = 0; index < segments.length; index += 1) {
      const segment = segments[index] ?? "";
      currentPath = joinPath(currentPath, segment);
      const isLast = index === segments.length - 1;
      let existing: Node | null = null;
      try {
        existing = await this.#resolveNode(currentPath);
      } catch (error) {
        if (!(error instanceof HoltFsError) || error.code !== "not_found") {
          throw error;
        }
      }
      if (existing !== null) {
        if (existing.kind !== "directory") {
          throw wrongKind(`${currentPath} exists and is not a directory`);
        }
        if (isLast && !parents) {
          throw new HoltFsError({
            code: "already_exists",
            message: `${currentPath} already exists`,
            hint: "pick another name, or use `parents: true` for idempotent mkdir",
            path: currentPath,
            constraint: "sibling_name",
            retryable: false,
          });
        }
        lastNode = existing;
        parentId = existing.id;
        continue;
      }
      if (!parents && !isLast) {
        throw notFound(currentPath);
      }
      const key = isLast ? options.idempotencyKey : undefined;
      const stageOptions: WriteOptions = key === undefined ? {} : { idempotencyKey: key };
      const created = await this.#createNode(
        parentId,
        segment,
        "directory",
        null,
        stageOptions,
      );
      lastNode = created;
      parentId = created.id;
    }
    if (lastNode === null) {
      throw internalError("mkdir produced no node");
    }
    return lastNode;
  }

  async move(source: string, destination: string, options: WriteOptions = {}): Promise<Node> {
    const from = validateWorkspacePath(source);
    const to = validateWorkspacePath(destination);
    if (from === "/" || to === "/") {
      throw new HoltFsError({
        code: "invalid_path",
        message: "cannot move or replace the workspace root",
        hint: "move a node below the root",
        path: from === "/" ? from : to,
        constraint: "workspace_path",
        retryable: false,
      });
    }
    const node = await this.#resolveNode(from);
    const parent = await this.#resolveParentForWrite(to);
    if (parent.node !== null && parent.node.kind !== "directory") {
      throw wrongKind(`${parentPath(to)} is not a directory`);
    }
    const context = operationContext(this.#actor, options.idempotencyKey);
    return this.#json<Node>("move", "op_move_node", "$1, $2, $3, $4::jsonb", [
      node.id,
      parent.id,
      baseName(to),
      context,
    ]);
  }

  async remove(path: string, recursive = false, options: WriteOptions = {}): Promise<number> {
    const normalized = validateWorkspacePath(path);
    if (normalized === "/") {
      throw new HoltFsError({
        code: "invalid_path",
        message: "cannot delete the workspace root",
        hint: "delete a node below the root",
        path: normalized,
        constraint: "workspace_path",
        retryable: false,
      });
    }
    const node = await this.#resolveNode(normalized);
    const context = operationContext(this.#actor, options.idempotencyKey);
    const affected = await this.#json<string | number>(
      "soft_delete",
      "op_soft_delete",
      "$1, $2, $3::jsonb",
      [node.id, recursive, context],
    );
    return Number(affected);
  }

  async restore(path: string, options: WriteOptions = {}): Promise<void> {
    const normalized = validateWorkspacePath(path);
    const node = await this.#resolveNode(normalized, true);
    if (node.deleted_at === null) {
      throw invalidInput(`${normalized} is not deleted; nothing to restore`, "restore_target");
    }
    const context = operationContext(this.#actor, options.idempotencyKey);
    await this.#void("restore", "op_restore", "$1, $2::jsonb", [node.id, context]);
  }

  async undo(path: string, toRevisionId: string, options: WriteOptions = {}): Promise<Revision> {
    if (this.#capabilities.revision_chain === "current_only") {
      throw unsupported("revision_chain", "undo is not available without a revision chain");
    }
    const normalized = validateWorkspacePath(path);
    validateUuid(toRevisionId, "to_revision_id");
    const node = await this.#resolveNode(normalized);
    if (node.kind !== "file") {
      throw new HoltFsError({
        code: "is_directory",
        message: `${normalized} is a directory`,
        hint: "undo applies to files only",
        path: normalized,
        constraint: "node_kind",
        retryable: false,
      });
    }
    const context = operationContext(this.#actor, options.idempotencyKey);
    return this.#json<Revision>("undo_node", "op_undo_node", "$1, $2, $3::jsonb", [
      node.id,
      toRevisionId,
      context,
    ]);
  }

  async savepoint(): Promise<Savepoint> {
    if (this.#capabilities.revision_chain === "current_only") {
      throw unsupported("revision_chain", "savepoint is not available without a revision chain");
    }
    const entries = await this.#json<readonly OpEntry[]>(
      "query_ops",
      "op_query_ops",
      "$1, $2::jsonb",
      [this.#workspace, { limit: 1 }],
    );
    const watermark = entries[0]?.log_id ?? NIL_UUID;
    return { workspace: this.#workspace, watermark, created_at: nowIso() };
  }

  async undoTo(savepoint: Savepoint, options: UndoToOptions = {}): Promise<UndoReport> {
    if (this.#capabilities.revision_chain === "current_only") {
      throw unsupported("revision_chain", "undoTo is not available without a revision chain");
    }
    validateUuid(savepoint.workspace, "savepoint_workspace");
    validateUuid(savepoint.watermark, "savepoint_watermark");
    if (savepoint.workspace !== this.#workspace) {
      throw invalidInput("savepoint belongs to a different workspace", "savepoint_workspace");
    }
    const policy: ConflictPolicy = options.onConflict ?? "skip";
    const context = operationContext(this.#actor, options.idempotencyKey);
    return this.#json<UndoReport>("undo_to", "op_undo_to", "$1, $2, $3, $4::jsonb", [
      this.#workspace,
      savepoint.watermark,
      policy,
      context,
    ]);
  }

  // ------------------------------------------------------------------
  // Staging
  // ------------------------------------------------------------------

  async stage(ttlMs = 30 * 60 * 1000, idempotencyKey?: string): Promise<StagingSession> {
    if (!Number.isFinite(ttlMs) || ttlMs <= 0) {
      throw invalidInput("staging TTL must be a positive number of milliseconds", "staging_ttl");
    }
    const ttlSecs = Math.floor(ttlMs / 1000);
    const ttlNanos = Math.floor((ttlMs - ttlSecs * 1000) * 1_000_000);
    const context = operationContext(this.#actor, idempotencyKey);
    const info = await this.#json<StagingSessionInfo>(
      "begin_staging",
      "op_begin_staging",
      "$1, $2, $3, $4::jsonb",
      [this.#workspace, ttlSecs, ttlNanos, context],
    );
    this.#ownedStaging.add(info.id);
    return new StagingSession(this, info);
  }

  /** @internal */
  async stagingWrite(
    sessionId: string,
    path: string,
    data: Uint8Array,
    options: WriteOptions,
  ): Promise<StagedOpRecord> {
    await this.#assertStagingOwned(sessionId);
    const normalized = validateWorkspacePath(path);
    this.#rejectCurrentOnlyBase(options.baseRevisionId, "staged write");
    const revision = this.#prepareRevision(normalized, data, options);
    return this.#appendStagedWrite(sessionId, normalized, revision, data);
  }

  /** @internal */
  async stagingEdit(
    sessionId: string,
    path: string,
    oldText: string,
    newText: string,
    options: WriteOptions,
  ): Promise<StagedOpRecord> {
    await this.#assertStagingOwned(sessionId);
    const normalized = validateWorkspacePath(path);
    if (oldText.length === 0) {
      throw invalidInput("edit pattern must not be empty", "edit_pattern");
    }
    this.#rejectCurrentOnlyBase(options.baseRevisionId, "staged edit");
    const node = await this.#resolveNode(normalized);
    if (node.kind !== "file") {
      throw wrongKind(`${normalized} is not a file`);
    }
    const content = await this.#readNode(node);
    const text = decodeUtf8(content.data, normalized);
    const matches = countOccurrences(text, oldText);
    if (matches === 0) {
      throw notFound(normalized);
    }
    if (matches > 1) {
      throw new HoltFsError({
        code: "conflict",
        message: `pattern is not unique in ${normalized} (${matches} matches)`,
        hint: "include more surrounding context to disambiguate",
        path: normalized,
        constraint: "edit_pattern",
        retryable: false,
      });
    }
    const updated = Buffer.from(text.replace(oldText, newText), "utf8");
    const base =
      this.#capabilities.revision_chain === "full"
        ? (options.baseRevisionId ?? node.current_revision_id)
        : null;
    const revision = this.#prepareRevision(normalized, updated, {
      mimeType: content.mimeType,
      ...(base === null ? {} : { baseRevisionId: base }),
    });
    return this.#appendStagedWrite(sessionId, normalized, revision, updated);
  }

  /** @internal */
  async stagingMkdir(
    sessionId: string,
    path: string,
    parents: boolean,
  ): Promise<StagedOpRecord> {
    await this.#assertStagingOwned(sessionId);
    const normalized = validateWorkspacePath(path);
    return this.#appendStaged(sessionId, {
      op: "mkdir",
      path: normalized,
      parents,
    });
  }

  /** @internal */
  async stagingMove(
    sessionId: string,
    source: string,
    destination: string,
  ): Promise<StagedOpRecord> {
    await this.#assertStagingOwned(sessionId);
    return this.#appendStaged(sessionId, {
      op: "move",
      source: validateWorkspacePath(source),
      destination: validateWorkspacePath(destination),
    });
  }

  /** @internal */
  async stagingRemove(
    sessionId: string,
    path: string,
    recursive: boolean,
  ): Promise<StagedOpRecord> {
    await this.#assertStagingOwned(sessionId);
    return this.#appendStaged(sessionId, {
      op: "delete",
      path: validateWorkspacePath(path),
      recursive,
    });
  }

  /** @internal */
  async stagingRestore(sessionId: string, path: string): Promise<StagedOpRecord> {
    await this.#assertStagingOwned(sessionId);
    return this.#appendStaged(sessionId, {
      op: "restore",
      path: validateWorkspacePath(path),
    });
  }

  /** @internal */
  async stagingInfo(sessionId: string): Promise<StagingSessionInfo> {
    return this.#stagingInfoChecked(sessionId);
  }

  /** @internal */
  async stagingCommit(sessionId: string, options: WriteOptions): Promise<StagedCommit> {
    await this.#assertStagingOwned(sessionId);
    const context = operationContext(this.#actor, options.idempotencyKey);
    return this.#json<StagedCommit>(
      "commit_staged",
      "op_commit_staged",
      "$1, $2::jsonb, $3",
      [sessionId, context, this.#limits.maxNodesPerWorkspace],
    );
  }

  /** @internal */
  async stagingAbort(sessionId: string): Promise<void> {
    await this.#assertStagingOwned(sessionId);
    const context = operationContext(this.#actor);
    await this.#void("abort_staged", "op_abort_staged", "$1, $2, $3::jsonb", [
      sessionId,
      null,
      context,
    ]);
  }

  async #appendStaged(sessionId: string, operation: StagedOperation): Promise<StagedOpRecord> {
    const context = operationContext(this.#actor);
    return this.#json<StagedOpRecord>(
      "append_staged",
      "op_append_staged",
      "$1, $2, $3::jsonb, $4::jsonb",
      [sessionId, randomUUID(), operation, context],
    );
  }

  async #appendStagedWrite(
    sessionId: string,
    path: string,
    revision: PreparedRevision,
    data: Uint8Array,
  ): Promise<StagedOpRecord> {
    const leaseId =
      revision.content.storage === "external"
        ? await this.#putExternal(sessionId, revision, data, true)
        : null;
    const operation: StagedOperation = {
      op: "write",
      path,
      revision: revision as PreparedRevision,
    };
    const result = await this.#appendStaged(sessionId, operation);
    if (leaseId !== null) {
      await this.#releaseLease(leaseId);
    }
    return result;
  }

  // ------------------------------------------------------------------
  // Uploads, adopt, GC
  // ------------------------------------------------------------------

  async requestUpload(path: string, options: UploadOptions): Promise<UploadTicket> {
    const normalized = validateWorkspacePath(path);
    this.#rejectCurrentOnlyBase(options.baseRevisionId, "requestUpload");
    if (!this.#capabilities.presign.put) {
      throw unsupported("presign_put", "this storage backend cannot presign PUT requests");
    }
    if (!Number.isFinite(options.ttlMs) || options.ttlMs <= 0) {
      throw invalidInput("upload TTL must be positive", "upload_ttl");
    }
    if (options.expectedSize > this.#limits.maxFileSize) {
      throw new HoltFsError({
        code: "quota_exceeded",
        message: `expected upload size ${options.expectedSize} exceeds max_file_size`,
        hint: "raise max_file_size or upload a smaller object",
        path: normalized,
        constraint: "max_file_size",
        retryable: false,
      });
    }
    const uploadId = randomUUID();
    const stagingKey = `staging/${this.#workspace}/${uploadId}`;
    const expiresAt = new Date(Date.now() + options.ttlMs).toISOString();
    const payload = {
      id: uploadId,
      workspace_id: this.#workspace,
      path: normalized,
      staging_key: stagingKey,
      expected_hash: options.expectedSha256,
      expected_size: options.expectedSize,
      mime_type: options.mimeType,
      base_revision_id: options.baseRevisionId ?? null,
      expires_at: expiresAt,
    };
    const context = operationContext(this.#actor, options.idempotencyKey);
    const request = await this.#json<UploadRequest>(
      "create_upload",
      "op_create_upload",
      "$1::jsonb, $2::jsonb",
      [payload, context],
    );
    const url = await this.#storage.presignPut?.(
      { kind: "managed", logicalKey: request.staging_key },
      Math.max(1, Math.ceil(options.ttlMs / 1000)),
      options.mimeType,
    );
    if (url === undefined) {
      throw unsupported("presign_put", "this storage backend cannot presign PUT requests");
    }
    return {
      upload_id: request.id,
      url,
      headers: {},
      expires_at: request.expires_at,
    };
  }

  async finalizeUpload(uploadId: string, options: WriteOptions = {}): Promise<Node> {
    validateUuid(uploadId, "upload_id");
    const request = await this.#json<UploadRequest>(
      "get_upload",
      "op_get_upload",
      "$1",
      [uploadId],
    );
    if (request.workspace_id !== this.#workspace) {
      throw notFound(`upload request ${uploadId}`);
    }
    if (request.status === "committed") {
      const replay = request.result;
      if (replay === null) {
        throw internalError("committed upload request has no persisted result");
      }
      if (replay.current_only_result !== undefined) {
        return replay.current_only_result.node;
      }
      return this.#getNodeById(replay.node_id);
    }
    if (request.status === "aborted") {
      throw new HoltFsError({
        code: "conflict",
        message: `upload request ${uploadId} is aborted`,
        hint: "request a fresh upload",
        path: null,
        constraint: "upload_status",
        retryable: false,
      });
    }
    if (Date.parse(request.expires_at) <= Date.now()) {
      await this.#void("expire_upload", "op_abort_upload", "$1, $2, $3::jsonb", [
        uploadId,
        nowIso(),
        operationContext(this.#actor),
      ]);
      throw new HoltFsError({
        code: "conflict",
        message: `upload request ${uploadId} has expired`,
        hint: "request a fresh upload",
        path: null,
        constraint: "upload_expiry",
        retryable: false,
      });
    }
    const staging: ObjectLocator = { kind: "managed", logicalKey: request.staging_key };
    const head = await this.#storage.head(staging);
    if (head.size_bytes !== request.expected_size) {
      throw new HoltFsError({
        code: "conflict",
        message: `uploaded object size ${head.size_bytes} does not match expected ${request.expected_size}`,
        hint: "re-upload the complete object",
        path: request.path,
        constraint: "expected_size",
        retryable: false,
      });
    }
    const data = await this.#storage.get(staging);
    const hash = sha256Hex(data);
    if (hash !== request.expected_hash) {
      throw new HoltFsError({
        code: "conflict",
        message: "uploaded object sha256 does not match the declared digest",
        hint: "re-upload the complete object",
        path: request.path,
        constraint: "expected_sha256",
        retryable: false,
      });
    }
    const contentKey = `content/${request.expected_hash}`;
    const destination: ObjectLocator = { kind: "managed", logicalKey: contentKey };
    const leaseId = randomUUID();
    await this.#acquireLease(leaseId, contentKey, new Date(Date.now() + OBJECT_LEASE_MS));
    try {
      await this.#storage.copy(staging, destination);
      const revision: PreparedRevision = {
        base_revision_id: request.base_revision_id,
        content: { storage: "external", content_key: contentKey },
        content_hash: request.expected_hash,
        size_bytes: request.expected_size,
        mime_type: request.mime_type,
        integrity_status: "verified",
        content_ownership: "managed",
        status: "committed",
        operation: "write",
      };
      const context = operationContext(this.#actor, options.idempotencyKey);
      const result = await this.#json<StoredUploadResult>(
        "commit_upload",
        "op_commit_upload",
        "$1, $2::jsonb, $3::jsonb",
        [uploadId, revision, context],
      );
      await this.#releaseLease(leaseId).catch(() => undefined);
      await this.#storage.delete(staging).catch(() => undefined);
      if (result.current_only_result !== undefined) {
        return result.current_only_result.node;
      }
      return this.#getNodeById(result.node_id);
    } catch (error) {
      await this.#releaseLease(leaseId).catch(() => undefined);
      throw error;
    }
  }

  async readUrl(path: string, ttlSec = 3600): Promise<string> {
    if (!Number.isInteger(ttlSec) || ttlSec <= 0) {
      throw invalidInput("readUrl TTL must be a positive integer of seconds", "read_url_ttl");
    }
    const normalized = validateWorkspacePath(path);
    const node = await this.#resolveNode(normalized);
    if (node.kind !== "file") {
      throw new HoltFsError({
        code: "is_directory",
        message: `${normalized} is a directory`,
        hint: "use readUrl on files only",
        path: normalized,
        constraint: "node_kind",
        retryable: false,
      });
    }
    if (!this.#capabilities.presign.get) {
      throw unsupported("presign_get", "this storage backend cannot presign GET requests");
    }
    const current = await this.#readCurrent(node.id);
    const facts = contentFacts(current);
    if (facts.content.storage === "inline") {
      throw invalidInput(
        `${normalized} is inline; use read() instead of readUrl()`,
        "content_storage",
      );
    }
    const locator = locatorForContent(facts.content.content_key, facts.content_ownership);
    const url = await this.#storage.presignGet?.(locator, ttlSec);
    if (url === undefined) {
      throw unsupported("presign_get", "this storage backend cannot presign GET requests");
    }
    return url;
  }

  async adopt(
    path: string,
    objectKey: string,
    policy: AdoptPolicy,
    options: WriteOptions = {},
  ): Promise<Node> {
    const normalized = validateWorkspacePath(path);
    if (options.baseRevisionId !== undefined) {
      validateUuid(options.baseRevisionId, "base_revision_id");
    }
    this.#rejectCurrentOnlyBase(options.baseRevisionId, "adopt");
    const key = validateAdoptedObjectKey(objectKey);
    const borrowed: ObjectLocator = { kind: "borrowed", objectKey: key };
    const head = await this.#storage.head(borrowed);
    if (head.size_bytes > this.#limits.maxFileSize) {
      throw new HoltFsError({
        code: "quota_exceeded",
        message: `adopted object size ${head.size_bytes} exceeds max_file_size`,
        hint: "raise max_file_size or adopt a smaller object",
        path: normalized,
        constraint: "max_file_size",
        retryable: false,
      });
    }
    let hash: string;
    let integrity: "verified" | "declared";
    let size: number;
    if (policy.mode === "verify") {
      const data = await this.#storage.get(borrowed);
      if (data.byteLength !== head.size_bytes) {
        throw new HoltFsError({
          code: "conflict",
          message: "adopted object size changed during verification",
          hint: "retry the adopt",
          path: normalized,
          constraint: "adopt_size",
          retryable: true,
        });
      }
      hash = sha256Hex(data);
      integrity = "verified";
      size = data.byteLength;
    } else {
      if (head.size_bytes !== policy.sizeBytes) {
        throw new HoltFsError({
          code: "conflict",
          message: `adopted object size ${head.size_bytes} does not match declared ${policy.sizeBytes}`,
          hint: "re-declare the object size",
          path: normalized,
          constraint: "adopt_size",
          retryable: false,
        });
      }
      hash = policy.sha256;
      integrity = "declared";
      size = head.size_bytes;
    }
    const revision: PreparedRevision = {
      base_revision_id: options.baseRevisionId ?? null,
      content: { storage: "external", content_key: key },
      content_hash: hash,
      size_bytes: size,
      mime_type: options.mimeType ?? guessMime(normalized),
      integrity_status: integrity,
      content_ownership: "borrowed",
      status: "committed",
      operation: "write",
    };
    const keyed = options.idempotencyKey;
    const semantic = keyed === undefined
      ? undefined
      : writeAtPathFingerprint(normalized, revision, this.#workspace);
    if (this.#capabilities.revision_chain === "current_only" && keyed !== undefined) {
      const replayed = await this.#lookupWriteResult(keyed, semantic ?? "");
      if (replayed !== null) {
        return replayed;
      }
    }
    const target = await this.#resolveWriteTarget(normalized);
    return this.#applyRevision(target, revision, undefined, keyed, semantic);
  }

  async gcOrphans(options: GcOptions): Promise<GcReport> {
    if (!this.#storage.capabilities().list) {
      throw unsupported("gc_orphans", "this storage backend cannot list objects");
    }
    if (!Number.isFinite(options.gracePeriodMs) || options.gracePeriodMs < 0) {
      throw invalidInput("GC grace period must be non-negative", "orphan_grace");
    }
    const batchSize = Math.min(
      positiveLimit(options.batchSize, "gc_batch_size"),
      MAX_REFERENCE_KEY_BATCH,
    );
    const cutoff = Date.now() - options.gracePeriodMs;
    const now = nowIso();
    let scanned = 0;
    let eligible = 0;
    let protectedCount = 0;
    const deleted: string[] = [];
    const wouldDelete: string[] = [];
    const failures: GcFailure[] = [];
    const pending: string[] = [];

    const flush = async (): Promise<void> => {
      if (pending.length === 0) return;
      const keys = pending.splice(0, pending.length);
      const live = await this.#json<readonly string[]>(
        "referenced_object_keys",
        "op_referenced_object_keys",
        "$1, $2",
        [keys, now],
      );
      const protectedKeys = new Set(live);
      for (const key of keys) {
        if (protectedKeys.has(key)) {
          protectedCount += 1;
        } else if (options.dryRun === true) {
          wouldDelete.push(key);
        } else {
          try {
            await this.#storage.delete({ kind: "managed", logicalKey: key });
            deleted.push(key);
          } catch (error) {
            failures.push({ key, error });
          }
        }
      }
    };

    for (const prefix of ["content/", "staging/"]) {
      const objects = await this.#storage.list(prefix);
      for (const object of objects) {
        if (!object.key.startsWith(prefix)) {
          throw new HoltFsError({
            code: "backend",
            message: `storage listing for ${prefix} returned an out-of-prefix key`,
            hint: null,
            path: null,
            constraint: "storage_listing",
            retryable: false,
          });
        }
        scanned += 1;
        if (object.last_modified.getTime() <= cutoff) {
          eligible += 1;
          pending.push(object.key);
          if (pending.length >= batchSize) {
            await flush();
          }
        }
      }
    }
    await flush();
    return {
      scanned_objects: scanned,
      eligible_objects: eligible,
      protected_objects: protectedCount,
      deleted_keys: deleted,
      would_delete_keys: wouldDelete,
      failures,
    };
  }

  // ------------------------------------------------------------------
  // Internals
  // ------------------------------------------------------------------

  async #handshake(): Promise<Capabilities> {
    const sql = `SELECT ${this.#schemaQ}.${quotePgIdent("capabilities")}() AS result`;
    let rows: readonly { result: unknown }[];
    try {
      rows = await runInSavepoint(this.#executor, this.#counter, async () => {
        const result = await this.#executor.query<{ result: unknown }>(sql);
        return result.rows;
      });
    } catch (error) {
      throw mapKernelProbeError("capabilities", error);
    }
    const row = rows[0];
    if (row === undefined || typeof row.result !== "object" || row.result === null) {
      throw internalError("capabilities() returned a malformed JSON snapshot");
    }
    const snapshot = row.result as Record<string, unknown>;
    if (snapshot["kernel_contract_version"] !== 1) {
      throw new HoltFsError({
        code: "schema_version_too_old",
        message: `PostgreSQL kernel contract version ${String(snapshot["kernel_contract_version"])} is not supported (expected 1)`,
        hint: "run `holtfs migrate up` with a matching runtime",
        path: null,
        constraint: "pg_kernel",
        retryable: false,
      });
    }
    const revisionChain = snapshot["revision_chain"];
    if (revisionChain !== "full" && revisionChain !== "current_only") {
      throw internalError("capabilities() returned an unknown revision_chain");
    }
    const layoutMode = snapshot["layout_mode"];
    if (layoutMode !== "managed" && layoutMode !== "bound") {
      throw internalError("capabilities() returned an unknown layout_mode");
    }
    const presign = this.#storage.capabilities();
    return {
      revision_chain: revisionChain,
      presign: { get: presign.presign_get, put: presign.presign_put },
      kernel_version: String(snapshot["kernel_version"] ?? ""),
      kernel_contract_version: 1,
      layout_mode: layoutMode,
      layout_contract_version: Number(snapshot["layout_contract_version"] ?? 0),
      layout_fingerprint: String(snapshot["layout_fingerprint"] ?? ""),
      schema_version: Number(snapshot["schema_version"] ?? 0),
    };
  }

  async #run<R>(
    op: string,
    sql: string,
    values: readonly unknown[] | undefined,
  ): Promise<readonly R[]> {
    try {
      return await runInSavepoint(this.#executor, this.#counter, async () => {
        const result = await this.#executor.query<R>(sql, values);
        return result.rows;
      });
    } catch (error) {
      throw mapPgError(op, error);
    }
  }

  async #json<T>(
    op: string,
    fn: string,
    placeholders: string,
    values: readonly unknown[],
  ): Promise<T> {
    const sql = `SELECT ${this.#schemaQ}.${quotePgIdent(fn)}(${placeholders}) AS result`;
    const rows = await this.#run<{ result: T }>(op, sql, values);
    const row = rows[0];
    if (row === undefined) {
      throw internalError(`${fn} returned no row`);
    }
    return row.result;
  }

  async #void(
    op: string,
    fn: string,
    placeholders: string,
    values: readonly unknown[],
  ): Promise<void> {
    const sql = `SELECT ${this.#schemaQ}.${quotePgIdent(fn)}(${placeholders})`;
    await this.#run<void>(op, sql, values);
  }

  async #resolveNode(path: string, includeDeleted = false): Promise<Node> {
    return this.#json<Node>("resolve_path", "op_resolve_path", "$1, $2, $3", [
      this.#workspace,
      path,
      includeDeleted,
    ]);
  }

  async #getNodeById(nodeId: string, includeDeleted = false): Promise<Node> {
    return this.#json<Node>("get_node", "op_get_node", "$1, $2, $3", [
      this.#workspace,
      nodeId,
      includeDeleted,
    ]);
  }

  async #assertNodeInWorkspace(nodeId: string): Promise<void> {
    try {
      await this.#getNodeById(nodeId, true);
    } catch (error) {
      if (error instanceof HoltFsError && error.code === "not_found") {
        throw notFound(`node ${nodeId}`);
      }
      throw error;
    }
  }

  async #stagingInfoChecked(sessionId: string): Promise<StagingSessionInfo> {
    validateUuid(sessionId, "staging_session_id");
    const info = await this.#json<StagingSessionInfo>(
      "get_staging",
      "op_get_staging",
      "$1",
      [sessionId],
    );
    if (info.workspace_id !== this.#workspace) {
      throw notFound(`staging session ${sessionId}`);
    }
    return info;
  }

  async #assertStagingOwned(sessionId: string): Promise<void> {
    if (this.#ownedStaging.has(sessionId)) {
      return;
    }
    await this.#stagingInfoChecked(sessionId);
    this.#ownedStaging.add(sessionId);
  }

  async #readCurrent(nodeId: string): Promise<CurrentContent> {
    return this.#json<CurrentContent>("read_current", "op_read_current", "$1", [nodeId]);
  }

  #prepareRevision(path: string, data: Uint8Array, options: WriteOptions): PreparedRevision {
    if (data.byteLength > this.#limits.maxFileSize) {
      throw new HoltFsError({
        code: "quota_exceeded",
        message: `content size ${data.byteLength} exceeds the ${this.#limits.maxFileSize}-byte max_file_size limit`,
        hint: "raise max_file_size or write a smaller file",
        path,
        constraint: "max_file_size",
        retryable: false,
      });
    }
    const mime = options.mimeType ?? guessMime(path);
    const hash = sha256Hex(data);
    const inline = isTextMime(mime) && data.byteLength <= this.#inlineThreshold;
    const content: RevisionContent = inline
      ? { storage: "inline", text: decodeUtf8(Buffer.from(data), path) }
      : { storage: "external", content_key: `content/${hash}` };
    return {
      base_revision_id: options.baseRevisionId ?? null,
      content,
      content_hash: hash,
      size_bytes: data.byteLength,
      mime_type: mime,
      integrity_status: "verified",
      content_ownership: "managed",
      status: "committed",
      operation: "write",
    };
  }

  async #resolveWriteTarget(path: string): Promise<WriteTarget> {
    try {
      const node = await this.#resolveNode(path);
      if (node.kind !== "file") {
        throw wrongKind(`${path} is a directory`);
      }
      return { kind: "existing", node };
    } catch (error) {
      if (!(error instanceof HoltFsError) || error.code !== "not_found") {
        throw error;
      }
      const parent = await this.#resolveParentForWrite(path);
      if (parent.node !== null && parent.node.kind !== "directory") {
        throw wrongKind(`${parentPath(path)} is not a directory`);
      }
      return { kind: "new", parent: parent.id, name: baseName(path) };
    }
  }

  async #resolveParentForWrite(
    path: string,
  ): Promise<{ readonly id: string | null; readonly node: Node | null }> {
    const parent = parentPath(path);
    if (parent === "/") {
      return { id: null, node: null };
    }
    const node = await this.#resolveNode(parent);
    return { id: node.id, node };
  }

  async #applyRevision(
    target: WriteTarget,
    revision: PreparedRevision,
    data: Uint8Array | undefined,
    idempotencyKey: string | undefined,
    semanticFingerprint: string | undefined,
  ): Promise<Node> {
    const context = operationContext(this.#actor, idempotencyKey, semanticFingerprint);
    const leaseId =
      revision.content.storage === "external" && data !== undefined
        ? await this.#putExternalForRevision(revision, data)
        : null;
    try {
      if (target.kind === "new") {
        // A create has no prior revision to compare against; never persist a
        // caller-supplied CAS base on the initial revision (matches L1 write).
        const createdRevision =
          revision.base_revision_id === null
            ? revision
            : { ...revision, base_revision_id: null };
        return await this.#createNode(
          target.parent,
          target.name,
          "file",
          createdRevision,
          { ...(idempotencyKey === undefined ? {} : { idempotencyKey }) },
          semanticFingerprint,
        );
      }
      const result = await this.#json<
        (Revision & { versioning: "versioned" }) | (Node & { versioning: "unversioned" })
      >("write_content", "op_write_content", "$1, $2::jsonb, $3::jsonb", [
        target.node.id,
        revision,
        context,
      ]);
      return result.versioning === "versioned"
        ? { ...target.node, current_revision_id: (result as Revision).id }
        : (result as Node);
    } finally {
      if (leaseId !== null) {
        await this.#releaseLease(leaseId).catch(() => undefined);
      }
    }
  }

  async #createNode(
    parent: string | null,
    name: string,
    kind: "file" | "directory",
    revision: PreparedRevision | null,
    options: WriteOptions,
    semanticFingerprint?: string,
  ): Promise<Node> {
    const context = operationContext(
      this.#actor,
      options.idempotencyKey,
      semanticFingerprint,
    );
    return this.#json<Node>("create_node", "op_create_node", "$1, $2, $3, $4, $5::jsonb, $6::jsonb, $7", [
      this.#workspace,
      parent,
      name,
      kind,
      revision,
      context,
      this.#limits.maxNodesPerWorkspace,
    ]);
  }

  async #putExternalForRevision(
    revision: PreparedRevision,
    data: Uint8Array,
  ): Promise<string> {
    if (revision.content.storage !== "external") {
      throw internalError("expected external content");
    }
    const contentKey = revision.content.content_key;
    const leaseId = randomUUID();
    await this.#acquireLease(leaseId, contentKey, new Date(Date.now() + OBJECT_LEASE_MS));
    try {
      await this.#storage.put(
        { kind: "managed", logicalKey: contentKey },
        data,
        revision.mime_type,
      );
      return leaseId;
    } catch (error) {
      await this.#releaseLease(leaseId).catch(() => undefined);
      throw error;
    }
  }

  async #putExternal(
    _sessionId: string,
    revision: PreparedRevision,
    data: Uint8Array,
    stagingLease: boolean,
  ): Promise<string> {
    if (revision.content.storage !== "external") {
      throw internalError("expected external content");
    }
    const contentKey = revision.content.content_key;
    const leaseId = randomUUID();
    const expires = new Date(Date.now() + (stagingLease ? 60 * 60 * 1000 : OBJECT_LEASE_MS));
    await this.#acquireLease(leaseId, contentKey, expires);
    try {
      await this.#storage.put(
        { kind: "managed", logicalKey: contentKey },
        data,
        revision.mime_type,
      );
      return leaseId;
    } catch (error) {
      await this.#releaseLease(leaseId).catch(() => undefined);
      throw error;
    }
  }

  async #acquireLease(leaseId: string, contentKey: string, expiresAt: Date): Promise<void> {
    const payload = {
      id: leaseId,
      workspace_id: this.#workspace,
      content_key: contentKey,
      expires_at: expiresAt.toISOString(),
      created_at: nowIso(),
    };
    await this.#void("acquire_lease", "op_acquire_lease", "$1::jsonb, $2::jsonb", [
      payload,
      operationContext(this.#actor),
    ]);
  }

  async #releaseLease(leaseId: string): Promise<void> {
    await this.#void("release_lease", "op_release_lease", "$1, $2::jsonb", [
      leaseId,
      operationContext(this.#actor),
    ]);
  }

  async #replayEdit(
    idempotencyKey: string,
    fingerprint: string,
    path: string,
  ): Promise<Node | null> {
    const entries = await this.#json<readonly OpEntry[]>(
      "query_ops",
      "op_query_ops",
      "$1, $2::jsonb",
      [this.#workspace, { idempotency_key: idempotencyKey, limit: 1 }],
    );
    const entry = entries[0];
    if (entry === undefined) {
      return null;
    }
    const detail = entry.detail;
    const stored =
      typeof detail === "object" && detail !== null && "request_fingerprint" in detail
        ? (detail as { request_fingerprint?: unknown }).request_fingerprint
        : undefined;
    if (stored !== fingerprint) {
      throw new HoltFsError({
        code: "idempotency_conflict",
        message: "idempotency key reused with a different edit request",
        hint: "use a fresh idempotency key, or replay the exact same edit",
        path,
        constraint: "idempotency_key",
        retryable: false,
      });
    }
    const receipt =
      typeof detail === "object" && detail !== null && "current_only_result" in detail
        ? (detail as { current_only_result?: { node?: unknown } }).current_only_result
        : undefined;
    if (
      receipt !== undefined &&
      typeof receipt === "object" &&
      receipt !== null &&
      receipt.node !== undefined
    ) {
      return receipt.node as Node;
    }
    return this.#resolveNode(path);
  }

  async #lookupWriteResult(key: string, fingerprint: string): Promise<Node | null> {
    return this.#json<Node | null>(
      "lookup_write_result",
      "op_lookup_write_result",
      "$1, $2, $3",
      [this.#workspace, key, fingerprint],
    );
  }

  #rejectCurrentOnlyBase(base: string | undefined, operation: string): void {
    if (base !== undefined && this.#capabilities.revision_chain === "current_only") {
      throw unsupported(
        "revision_base",
        `${operation} with baseRevisionId is not available on current_only layouts`,
      );
    }
  }
}

/** A persisted staging session scoped to the client that opened it. */
export class StagingSession {
  readonly #ops: StagingOps;
  readonly #info: StagingSessionInfo;
  readonly id: string;
  readonly expiresAt: string;

  constructor(ops: StagingOps, info: StagingSessionInfo) {
    this.#ops = ops;
    this.#info = info;
    this.id = info.id;
    this.expiresAt = info.expires_at;
  }

  async info(): Promise<StagingSessionInfo> {
    return this.#ops.stagingInfo(this.id);
  }

  async write(path: string, data: Uint8Array, options: WriteOptions = {}): Promise<StagedOpRecord> {
    return this.#ops.stagingWrite(this.id, path, data, options);
  }

  async edit(
    path: string,
    oldText: string,
    newText: string,
    options: WriteOptions = {},
  ): Promise<StagedOpRecord> {
    return this.#ops.stagingEdit(this.id, path, oldText, newText, options);
  }

  async mkdir(path: string, parents = false): Promise<StagedOpRecord> {
    return this.#ops.stagingMkdir(this.id, path, parents);
  }

  async move(source: string, destination: string): Promise<StagedOpRecord> {
    return this.#ops.stagingMove(this.id, source, destination);
  }

  async remove(path: string, recursive = false): Promise<StagedOpRecord> {
    return this.#ops.stagingRemove(this.id, path, recursive);
  }

  async restore(path: string): Promise<StagedOpRecord> {
    return this.#ops.stagingRestore(this.id, path);
  }

  async commit(options: WriteOptions = {}): Promise<StagedCommit> {
    return this.#ops.stagingCommit(this.id, options);
  }

  async abort(): Promise<void> {
    return this.#ops.stagingAbort(this.id);
  }

  /** The session snapshot captured when `stage()` returned. */
  get snapshot(): StagingSessionInfo {
    return this.#info;
  }
}

function placeholderCapabilities(storage: StorageBackend): Capabilities {
  const caps = storage.capabilities();
  return {
    revision_chain: "full",
    presign: { get: caps.presign_get, put: caps.presign_put },
    kernel_version: "",
    kernel_contract_version: 0,
    layout_mode: "managed",
    layout_contract_version: 0,
    layout_fingerprint: "",
    schema_version: 0,
  };
}

function resolveLimits(options: LimitsOptions | undefined): ResolvedLimits {
  const maxFileSize = options?.maxFileSize ?? 256 * 1024 * 1024;
  const maxNodesPerWorkspace = options?.maxNodesPerWorkspace ?? 1_000_000;
  const maxFindResults = options?.maxFindResults ?? 10_000;
  const maxGrepResults = options?.maxGrepResults ?? 10_000;
  const maxOutputBytes = options?.maxOutputBytes ?? 16 * 1024 * 1024;
  return {
    maxFileSize,
    maxNodesPerWorkspace,
    maxFindResults,
    maxGrepResults,
    maxOutputBytes,
  };
}

function positiveLimit(value: number, constraint: string): number {
  if (!Number.isInteger(value) || value <= 0) {
    throw invalidInput(`${constraint} must be a positive integer`, constraint);
  }
  return value;
}

function contentFacts(current: CurrentContent): {
  readonly content: RevisionContent;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly integrity_status: "verified" | "declared";
  readonly content_ownership: ContentOwnership;
} {
  return {
    content: current.content,
    size_bytes: current.size_bytes,
    mime_type: current.mime_type,
    integrity_status: current.integrity_status,
    content_ownership: current.content_ownership,
  };
}

function decodeUtf8(data: Uint8Array, path: string): string {
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(data);
  } catch {
    throw invalidInput(`${path} is not valid UTF-8 text`, "content_encoding");
  }
}

function countOccurrences(haystack: string, needle: string): number {
  if (needle.length === 0) return 0;
  let count = 0;
  let index = haystack.indexOf(needle);
  while (index !== -1) {
    count += 1;
    index = haystack.indexOf(needle, index + needle.length);
  }
  return count;
}

function wrongKind(message: string): HoltFsError {
  return new HoltFsError({
    code: "wrong_kind",
    message,
    hint: "stat the path and use the matching operation",
    path: null,
    constraint: "node_kind",
    retryable: false,
  });
}
