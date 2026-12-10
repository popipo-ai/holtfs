/**
 * `@holtfs/pg` — a zero-FFI TypeScript thin client for the HoltFS PostgreSQL
 * static-function kernel (0024 / 0025 Phase 6).
 *
 * No native addon, no platform-specific binary, no compilation hook: the whole
 * package is TypeScript over the `pg` wire protocol plus optional object-store
 * SDKs supplied through structural interfaces.
 */

export {
  CODE_TO_PG_SQLSTATE,
  FsErrorFields,
  HoltFsError,
  PG_SQLSTATE_TO_CODE,
  invalidInput,
  mapKernelProbeError,
  mapPgError,
  unsupported,
} from "./errors.js";

export {
  type PgExecutor,
  type PgQueryResult,
  SavepointCounter,
  type DrizzleSqlRaw,
  drizzleExecutor,
  poolExecutor,
  runInSavepoint,
  transactionExecutor,
} from "./executor.js";

export {
  MAX_SEGMENT_BYTES,
  baseName,
  joinPath,
  locatorForContent,
  parentPath,
  quotePgIdent,
  validateActor,
  validateAdoptedObjectKey,
  validateGrepPattern,
  validateNameGlob,
  validateObjectKey,
  validateObjectLocator,
  validateSchemaName,
  validateUuid,
  validateWorkspacePath,
} from "./validate.js";

export {
  MemoryStorage,
  type S3ClientLike,
  type S3Commands,
  type S3Presign,
  type S3StorageOptions,
  type StorageBackend,
  type StoragePrefixOptions,
  type SupabaseBucketLike,
  type SupabaseStorageOptions,
  createOssStorage,
  createS3Storage,
  createSupabaseStorage,
  guardStorageBackend,
  type OssClientLike,
  type OssStorageOptions,
} from "./storage.js";

export {
  HoltFsPgClient,
  StagingSession,
  type FileContent,
  type GcFailure,
  type GcOptions,
  type GcReport,
  type HoltFsPgClientOptions,
  type LimitsOptions,
  type LogOptions,
  type SearchOptions,
  type StagingOps,
  type UndoToOptions,
  type UploadOptions,
  type WriteOptions,
} from "./client.js";

export {
  BUILTIN_DESCRIPTIONS,
  HoltFsBash,
  type BashResult,
  type CommandContext,
  type CommandHandler,
  type CommandResult,
  type CustomCommand,
  type HoltFsBashOptions,
  type WriteMode,
  builtinNames,
} from "./bash.js";

export {
  buildPrompt,
  createHoltfsBashTool,
  type HoltfsBashTool,
  type HoltfsBashToolOptions,
  type HoltfsBashToolResult,
} from "./tool.js";

export type {
  Actor,
  AdoptPolicy,
  Capabilities,
  ConflictPolicy,
  ContentOwnership,
  ContentSnapshot,
  CurrentContent,
  CurrentOnlyWriteReceipt,
  GrepHit,
  IntegrityStatus,
  Node,
  NodeEntry,
  NodeKind,
  NodeStat,
  ObjectLocator,
  OpEntry,
  RevertedOp,
  Revision,
  RevisionChain,
  RevisionContent,
  Savepoint,
  StagedCommit,
  StagedOperation,
  StagedOpRecord,
  StagedOpResult,
  StagedRevision,
  StagingSessionInfo,
  StorageCapabilities,
  StorageKind,
  StorageObject,
  StoredUploadResult,
  UndoConflict,
  UndoReport,
  UploadCommit,
  UploadRequest,
  UploadTicket,
} from "./types.js";
