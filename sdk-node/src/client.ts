import { encodeConfig, millisecondsToNanos, positiveInteger, type Config } from "./config.js";
import { ClientClosedError, fromNativeError, invalidInput } from "./errors.js";
import { NativeClientConstructor, type NativeClient } from "./native.js";
import type {
  AdoptPolicy,
  Capabilities,
  FileContent,
  GcOptions,
  GcReport,
  GrepHit,
  Node,
  NodeEntry,
  NodeStat,
  OpEntry,
  Revision,
  Savepoint,
  ShellResult,
  StagedCommit,
  StagedOpRecord,
  StagingSessionInfo,
  UndoOptions,
  UndoReport,
  UploadOptions,
  UploadTicket,
  WriteOptions,
} from "./types.js";

type Operation<T> = (operationId: number) => Promise<T>;

const finalizers = new FinalizationRegistry<NativeClient>((native) => {
  void native.close().catch(() => undefined);
});

/** Async client bound to one workspace and actor. */
export class Client {
  readonly #native: NativeClient;
  readonly #maxFileSize: number;
  readonly #finalizerToken = {};
  readonly #active = new Set<Promise<unknown>>();
  readonly #activeIds = new Set<number>();
  #nextOperationId = 0;
  #closing = false;
  #closePromise: Promise<void> | undefined;

  private constructor(native: NativeClient, maxFileSize: number) {
    this.#native = native;
    this.#maxFileSize = maxFileSize;
    finalizers.register(this, native, this.#finalizerToken);
  }

  /** Construct and asynchronously open a workspace facade. */
  static async open(
    config: Config,
    workspace: string,
    actor: string,
    signal?: AbortSignal,
  ): Promise<Client> {
    const encoded = encodeConfig(config);
    let native: NativeClient;
    try {
      native = new NativeClientConstructor(encoded.json, workspace, actor);
    } catch (error) {
      throw fromNativeError(error);
    }
    const client = new Client(native, encoded.maxFileSize);
    try {
      await client.#run(signal, (operationId) => native.open(operationId));
      return client;
    } catch (error) {
      await client.close().catch(() => undefined);
      throw error;
    }
  }

  async mkdir(path: string, parents = false, signal?: AbortSignal): Promise<Node> {
    return this.#json(signal, (operationId) => this.#native.mkdir(operationId, path, parents));
  }

  async write(
    path: string,
    content: Uint8Array,
    options: WriteOptions = {},
    signal?: AbortSignal,
  ): Promise<Node> {
    const owned = Buffer.from(content);
    return this.#json(signal, (operationId) =>
      this.#native.write(operationId, path, owned, encodeWriteOptions(options)),
    );
  }

  async read(path: string, signal?: AbortSignal): Promise<FileContent> {
    const result = await this.#run(signal, (operationId) => this.#native.read(operationId, path));
    return { data: Buffer.from(result.data), mimeType: result.mimeType, inline: result.inline };
  }

  async readUrl(path: string, ttlMs: number, signal?: AbortSignal): Promise<string> {
    const ttlNanos = millisecondsToNanos(ttlMs, "read_url_ttl");
    return this.#run(signal, (operationId) => this.#native.readUrl(operationId, path, ttlNanos));
  }

  async edit(
    path: string,
    oldText: string,
    newText: string,
    options: WriteOptions = {},
    signal?: AbortSignal,
  ): Promise<Node> {
    return this.#json(signal, (operationId) =>
      this.#native.edit(operationId, path, oldText, newText, encodeWriteOptions(options)),
    );
  }

  async move(source: string, destination: string, signal?: AbortSignal): Promise<Node> {
    return this.#json(signal, (operationId) =>
      this.#native.movePath(operationId, source, destination),
    );
  }

  async remove(path: string, recursive = false, signal?: AbortSignal): Promise<number> {
    // D-004: the native side returns i64; a plain number keeps the JS surface simple.
    const affected = await this.#run(signal, (operationId) =>
      this.#native.remove(operationId, path, recursive),
    );
    if (!Number.isSafeInteger(affected) || affected < 0) {
      throw invalidInput("native affected-node count exceeds JavaScript range", "native_boundary");
    }
    return affected;
  }

  async restore(path: string, signal?: AbortSignal): Promise<void> {
    await this.#run(signal, (operationId) => this.#native.restore(operationId, path));
  }

  async list(path: string, signal?: AbortSignal): Promise<readonly NodeEntry[]> {
    return this.#json(signal, (operationId) => this.#native.list(operationId, path));
  }

  async find(path: string, glob: string, signal?: AbortSignal): Promise<readonly NodeEntry[]> {
    return this.#json(signal, (operationId) => this.#native.find(operationId, path, glob));
  }

  async grep(
    path: string,
    pattern: string,
    ignoreCase = false,
    signal?: AbortSignal,
  ): Promise<readonly GrepHit[]> {
    return this.#json(signal, (operationId) =>
      this.#native.grep(operationId, path, pattern, ignoreCase),
    );
  }

  async stat(path: string, signal?: AbortSignal): Promise<NodeStat> {
    return this.#json(signal, (operationId) => this.#native.stat(operationId, path));
  }

  async log(path: string | undefined, last = 100, signal?: AbortSignal): Promise<readonly OpEntry[]> {
    positiveInteger(last, "log_last");
    return this.#json(signal, (operationId) => this.#native.log(operationId, path, last));
  }

  async undo(path: string, revisionId: string, signal?: AbortSignal): Promise<Revision> {
    return this.#json(signal, (operationId) =>
      this.#native.undo(operationId, path, revisionId),
    );
  }

  /** Read the current op-log watermark as a serializable savepoint token (spec 0013). */
  async savepoint(signal?: AbortSignal): Promise<Savepoint> {
    return this.#json(signal, (operationId) => this.#native.savepoint(operationId));
  }

  /**
   * Report the workspace capability declaration (spec 0019 §6): the revision-chain
   * profile and storage presign support, synthesized once at open.
   */
  async capabilities(signal?: AbortSignal): Promise<Capabilities> {
    return this.#json(signal, (operationId) => this.#native.capabilities(operationId));
  }

  /** Session-level undo: forward-compensate every write after the watermark. */
  async undoTo(
    savepoint: Savepoint,
    options: UndoOptions = {},
    signal?: AbortSignal,
  ): Promise<UndoReport> {
    return this.#json(signal, (operationId) =>
      this.#native.undoTo(
        operationId,
        JSON.stringify(savepoint),
        JSON.stringify({
          idempotencyKey: options.idempotencyKey,
          onConflict: options.onConflict,
        }),
      ),
    );
  }

  async stage(
    ttlMs: number,
    idempotencyKey?: string,
    signal?: AbortSignal,
  ): Promise<StagingSession> {
    const ttlNanos = millisecondsToNanos(ttlMs, "staging_ttl");
    const info = await this.#json<StagingSessionInfo>(signal, (operationId) =>
      this.#native.stage(operationId, ttlNanos, idempotencyKey),
    );
    return new StagingSession(this, info.id, info);
  }

  async requestUpload(
    path: string,
    options: UploadOptions,
    signal?: AbortSignal,
  ): Promise<UploadTicket> {
    const expectedSize = nonnegativeInteger(options.expectedSize, "expected_size");
    const ttlNanos = millisecondsToNanos(options.ttlMs, "upload_ttl");
    return this.#json(signal, (operationId) =>
      this.#native.requestUpload(
        operationId,
        path,
        options.expectedSha256,
        expectedSize,
        options.mimeType,
        ttlNanos,
        encodeWriteOptions(options.write ?? {}),
      ),
    );
  }

  async finalizeUpload(uploadId: string, signal?: AbortSignal): Promise<Node> {
    return this.#json(signal, (operationId) =>
      this.#native.finalizeUpload(operationId, uploadId),
    );
  }

  async adopt(
    path: string,
    key: string,
    policy: AdoptPolicy,
    options: WriteOptions = {},
    signal?: AbortSignal,
  ): Promise<Node> {
    const declaredSize =
      policy.mode === "declare" ? nonnegativeInteger(policy.sizeBytes, "declared_size") : undefined;
    return this.#json(signal, (operationId) =>
      this.#native.adopt(
        operationId,
        path,
        key,
        policy.mode,
        policy.mode === "declare" ? policy.sha256 : undefined,
        declaredSize,
        encodeWriteOptions(options),
      ),
    );
  }

  async gcOrphans(options: GcOptions, signal?: AbortSignal): Promise<GcReport> {
    const graceNanos = millisecondsToNanos(options.gracePeriodMs, "orphan_grace");
    const batchSize = positiveInteger(options.batchSize, "gc_batch_size");
    if (batchSize > 0xffff_ffff) {
      throw invalidInput("gc_batch_size exceeds the native u32 range", "gc_batch_size");
    }
    return this.#json(signal, (operationId) =>
      this.#native.gcOrphans(operationId, graceNanos, batchSize, options.dryRun ?? false),
    );
  }

  async exec(source: string, signal?: AbortSignal): Promise<ShellResult> {
    const result = await this.#run(signal, (operationId) => this.#native.exec(operationId, source));
    return { status: result.status, stdout: Buffer.from(result.stdout), stderr: result.stderr };
  }

  async close(): Promise<void> {
    if (this.#closePromise !== undefined) {
      return this.#closePromise;
    }
    this.#closing = true;
    finalizers.unregister(this.#finalizerToken);
    this.#closePromise = (async () => {
      try {
        await this.#native.close();
      } catch (error) {
        throw fromNativeError(error);
      } finally {
        await Promise.allSettled([...this.#active]);
        this.#activeIds.clear();
      }
    })();
    return this.#closePromise;
  }

  /** @internal */
  async stagingInfo(sessionId: string, signal?: AbortSignal): Promise<StagingSessionInfo> {
    return this.#json(signal, (operationId) => this.#native.stagingInfo(operationId, sessionId));
  }

  /** @internal */
  async stagingWrite(sessionId: string, path: string, content: Uint8Array, options: WriteOptions, signal?: AbortSignal): Promise<StagedOpRecord> {
    const owned = Buffer.from(content);
    return this.#json(signal, (operationId) =>
      this.#native.stagingWrite(operationId, sessionId, path, owned, encodeWriteOptions(options)),
    );
  }

  /** @internal */
  async stagingEdit(sessionId: string, path: string, oldText: string, newText: string, options: WriteOptions, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#json(signal, (operationId) =>
      this.#native.stagingEdit(operationId, sessionId, path, oldText, newText, encodeWriteOptions(options)),
    );
  }

  /** @internal */
  async stagingMkdir(sessionId: string, path: string, parents: boolean, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#json(signal, (operationId) =>
      this.#native.stagingMkdir(operationId, sessionId, path, parents),
    );
  }

  /** @internal */
  async stagingMove(sessionId: string, source: string, destination: string, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#json(signal, (operationId) =>
      this.#native.stagingMove(operationId, sessionId, source, destination),
    );
  }

  /** @internal */
  async stagingRemove(sessionId: string, path: string, recursive: boolean, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#json(signal, (operationId) =>
      this.#native.stagingRemove(operationId, sessionId, path, recursive),
    );
  }

  /** @internal */
  async stagingRestore(sessionId: string, path: string, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#json(signal, (operationId) =>
      this.#native.stagingRestore(operationId, sessionId, path),
    );
  }

  /** @internal */
  async stagingCommit(sessionId: string, signal?: AbortSignal): Promise<StagedCommit> {
    return this.#json(signal, (operationId) => this.#native.stagingCommit(operationId, sessionId));
  }

  /** @internal */
  async stagingAbort(sessionId: string, signal?: AbortSignal): Promise<void> {
    await this.#run(signal, (operationId) => this.#native.stagingAbort(operationId, sessionId));
  }

  async #json<T>(signal: AbortSignal | undefined, operation: Operation<string>): Promise<T> {
    const encoded = await this.#run(signal, operation);
    try {
      return JSON.parse(encoded) as T;
    } catch (error) {
      throw invalidInput(`failed to decode native result: ${error instanceof Error ? error.message : "unknown JSON error"}`, "native_boundary");
    }
  }

  async #run<T>(signal: AbortSignal | undefined, operation: Operation<T>): Promise<T> {
    if (this.#closing) {
      throw new ClientClosedError();
    }
    if (signal?.aborted === true) {
      throw abortReason(signal);
    }
    const operationId = this.#allocateOperationId();
    try {
      this.#native.beginOperation(operationId);
    } catch (error) {
      this.#activeIds.delete(operationId);
      throw fromNativeError(error);
    }

    let aborted = false;
    const onAbort = (): void => {
      aborted = true;
      this.#native.cancelOperation(operationId);
    };
    signal?.addEventListener("abort", onAbort, { once: true });
    let active: Promise<T>;
    try {
      active = operation(operationId);
    } catch (error) {
      this.#native.abandonOperation(operationId);
      signal?.removeEventListener("abort", onAbort);
      this.#activeIds.delete(operationId);
      throw fromNativeError(error);
    }
    this.#active.add(active);
    try {
      const value = await active;
      if (aborted && signal !== undefined) {
        throw abortReason(signal);
      }
      return value;
    } catch (error) {
      if (aborted && signal !== undefined) {
        throw abortReason(signal);
      }
      throw fromNativeError(error);
    } finally {
      signal?.removeEventListener("abort", onAbort);
      this.#active.delete(active);
      this.#activeIds.delete(operationId);
    }
  }

  #allocateOperationId(): number {
    // D-004: the id space wraps inside the exact-integer range shared with the
    // native i64 ABI (was 1..=2^32-1 before 0.2.0).
    for (let attempt = 0; attempt < 0xffff_ffff; attempt += 1) {
      this.#nextOperationId = (this.#nextOperationId % Number.MAX_SAFE_INTEGER) + 1;
      if (!this.#activeIds.has(this.#nextOperationId)) {
        this.#activeIds.add(this.#nextOperationId);
        return this.#nextOperationId;
      }
    }
    throw invalidInput("operation id space is exhausted", "operation_id");
  }
}

/** Persistent multi-operation write set attached to one Client. */
export class StagingSession {
  readonly id: string;
  readonly initialInfo: StagingSessionInfo;
  readonly #client: Client;

  /** @internal */
  constructor(client: Client, id: string, initialInfo: StagingSessionInfo) {
    this.#client = client;
    this.id = id;
    this.initialInfo = initialInfo;
  }

  info(signal?: AbortSignal): Promise<StagingSessionInfo> {
    return this.#client.stagingInfo(this.id, signal);
  }

  write(path: string, content: Uint8Array, options: WriteOptions = {}, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#client.stagingWrite(this.id, path, content, options, signal);
  }

  edit(path: string, oldText: string, newText: string, options: WriteOptions = {}, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#client.stagingEdit(this.id, path, oldText, newText, options, signal);
  }

  mkdir(path: string, parents = false, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#client.stagingMkdir(this.id, path, parents, signal);
  }

  move(source: string, destination: string, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#client.stagingMove(this.id, source, destination, signal);
  }

  remove(path: string, recursive = false, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#client.stagingRemove(this.id, path, recursive, signal);
  }

  restore(path: string, signal?: AbortSignal): Promise<StagedOpRecord> {
    return this.#client.stagingRestore(this.id, path, signal);
  }

  commit(signal?: AbortSignal): Promise<StagedCommit> {
    return this.#client.stagingCommit(this.id, signal);
  }

  abort(signal?: AbortSignal): Promise<void> {
    return this.#client.stagingAbort(this.id, signal);
  }
}

function encodeWriteOptions(options: WriteOptions): string {
  return JSON.stringify({
    baseRevisionId: options.baseRevisionId,
    mimeType: options.mimeType,
    idempotencyKey: options.idempotencyKey,
  });
}

function nonnegativeInteger(value: number, constraint: string): number {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw invalidInput(`${constraint} must be a non-negative safe integer`, constraint);
  }
  return value;
}

function abortReason(signal: AbortSignal): Error {
  if (signal.reason instanceof Error) {
    return signal.reason;
  }
  const error = new Error("operation was aborted", { cause: signal.reason });
  error.name = "AbortError";
  return error;
}
