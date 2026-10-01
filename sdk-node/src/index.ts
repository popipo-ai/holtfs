export { Client, StagingSession } from "./client.js";
export type { Config, DatabaseConfig, Limits, StorageConfig } from "./config.js";
export { ClientClosedError, HoltFsError } from "./errors.js";
export type { FsErrorFields } from "./errors.js";
export {
  HoltFsFileSystem,
  UnsupportedFsOperationError,
  byteStringToBuffer,
  createRestrictedBash,
} from "./just-bash-fs.js";
export type { RestrictedBashOptions } from "./just-bash-fs.js";
export type {
  Actor,
  AdoptPolicy,
  Capabilities,
  ConflictPolicy,
  ContentOwnership,
  FileContent,
  GcFailure,
  GcOptions,
  GcReport,
  GrepHit,
  IntegrityStatus,
  Node,
  NodeEntry,
  NodeKind,
  NodeStat,
  OpEntry,
  PresignSupport,
  Revision,
  RevisionChain,
  RevisionContent,
  RevertedOp,
  Savepoint,
  ShellResult,
  StagedCommit,
  StagedOperation,
  StagedOpRecord,
  StagedOpResult,
  StagedRevision,
  StagingSessionInfo,
  Storage,
  UndoConflict,
  UndoOptions,
  UndoReport,
  UploadOptions,
  UploadTicket,
  WriteOptions,
} from "./types.js";
