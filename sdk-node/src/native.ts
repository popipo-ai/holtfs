import path from "node:path";

interface NativeReadResult {
  readonly data: Buffer;
  readonly mimeType: string;
  readonly inline: boolean;
}

interface NativeShellResult {
  readonly status: number;
  readonly stdout: Buffer;
  readonly stderr: string;
}

export interface NativeClient {
  beginOperation(operationId: number): void;
  cancelOperation(operationId: number): boolean;
  abandonOperation(operationId: number): boolean;
  open(operationId: number): Promise<void>;
  mkdir(operationId: number, path: string, parents: boolean): Promise<string>;
  write(operationId: number, path: string, content: Buffer, optionsJson: string): Promise<string>;
  read(operationId: number, path: string): Promise<NativeReadResult>;
  readUrl(operationId: number, path: string, ttlNanos: number): Promise<string>;
  edit(operationId: number, path: string, oldText: string, newText: string, optionsJson: string): Promise<string>;
  movePath(operationId: number, source: string, destination: string): Promise<string>;
  remove(operationId: number, path: string, recursive: boolean): Promise<string>;
  restore(operationId: number, path: string): Promise<void>;
  list(operationId: number, path: string): Promise<string>;
  find(operationId: number, path: string, glob: string): Promise<string>;
  grep(operationId: number, path: string, pattern: string, ignoreCase: boolean): Promise<string>;
  stat(operationId: number, path: string): Promise<string>;
  log(operationId: number, path: string | undefined, last: number): Promise<string>;
  undo(operationId: number, path: string, revisionId: string): Promise<string>;
  savepoint(operationId: number): Promise<string>;
  undoTo(operationId: number, savepointJson: string, optionsJson: string): Promise<string>;
  stage(operationId: number, ttlNanos: number, idempotencyKey: string | undefined): Promise<string>;
  stagingInfo(operationId: number, sessionId: string): Promise<string>;
  stagingWrite(operationId: number, sessionId: string, path: string, content: Buffer, optionsJson: string): Promise<string>;
  stagingEdit(operationId: number, sessionId: string, path: string, oldText: string, newText: string, optionsJson: string): Promise<string>;
  stagingMkdir(operationId: number, sessionId: string, path: string, parents: boolean): Promise<string>;
  stagingMove(operationId: number, sessionId: string, source: string, destination: string): Promise<string>;
  stagingRemove(operationId: number, sessionId: string, path: string, recursive: boolean): Promise<string>;
  stagingRestore(operationId: number, sessionId: string, path: string): Promise<string>;
  stagingCommit(operationId: number, sessionId: string): Promise<string>;
  stagingAbort(operationId: number, sessionId: string): Promise<void>;
  requestUpload(operationId: number, path: string, expectedSha256: string, expectedSize: number, mimeType: string, ttlNanos: number, optionsJson: string): Promise<string>;
  finalizeUpload(operationId: number, uploadId: string): Promise<string>;
  adopt(operationId: number, path: string, key: string, mode: string, declaredSha256: string | undefined, declaredSize: number | undefined, optionsJson: string): Promise<string>;
  gcOrphans(operationId: number, graceNanos: number, batchSize: number, dryRun: boolean): Promise<string>;
  exec(operationId: number, source: string): Promise<NativeShellResult>;
  close(): Promise<void>;
}

interface NativeModule {
  readonly NativeClient: new (configJson: string, workspace: string, actor: string) => NativeClient;
  readonly builtinCommandCatalogJson: () => string;
}

const bindingPath = path.join(__dirname, "..", "holtfs-sdk-node.linux-x64-gnu.node");

// eslint-disable-next-line @typescript-eslint/no-require-imports -- native addons use CommonJS loading.
const nativeModule = require(bindingPath) as NativeModule;

export const NativeClientConstructor = nativeModule.NativeClient;

export function nativeBuiltinCommandCatalogJson(): string {
  return nativeModule.builtinCommandCatalogJson();
}
