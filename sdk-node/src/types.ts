export type NodeKind = "file" | "directory";
export type Storage = "inline" | "external";
export type IntegrityStatus = "verified" | "declared";
export type ContentOwnership = "managed" | "borrowed";

export interface WriteOptions {
  readonly baseRevisionId?: string;
  readonly mimeType?: string;
  readonly idempotencyKey?: string;
}

export interface FileContent {
  readonly data: Buffer;
  readonly mimeType: string;
  readonly inline: boolean;
}

export interface ShellResult {
  readonly status: number;
  readonly stdout: Buffer;
  readonly stderr: string;
}

/** Static, versioned discovery contract for the restricted Rust L2 shell. */
export interface CommandCatalog {
  readonly schema_version: number;
  readonly surface_id: string;
  readonly surface_version: string;
  readonly implementation_version: string;
  readonly fingerprint: string;
  readonly grammar: ShellGrammar;
  readonly commands: readonly CommandSpec[];
}

export interface ShellGrammar {
  readonly quoting: readonly string[];
  readonly composition: readonly string[];
  readonly redirections: readonly RedirectionSpec[];
  readonly option_terminator: string;
  readonly unsupported_error_code: string;
  readonly limits: readonly string[];
}

export interface RedirectionSpec {
  readonly operator: string;
  readonly commands: readonly string[];
  readonly effect: string;
}

export interface CommandSpec {
  readonly name: string;
  readonly usage: string;
  readonly summary: string;
  readonly category: string;
  readonly stdin: string;
  readonly stdout: string;
  readonly mutation: MutationSpec;
  readonly options: readonly CommandOption[];
  readonly statuses: readonly ExitStatusSpec[];
  readonly runtime_requirements: readonly string[];
  readonly examples: readonly CommandExample[];
}

export interface MutationSpec {
  readonly behavior: string;
  readonly forms: readonly string[];
}

export interface CommandOption {
  readonly forms: readonly string[];
  readonly value_name: string | null;
  readonly description: string;
}

export interface ExitStatusSpec {
  readonly status: number;
  readonly meaning: string;
}

export interface CommandExample {
  readonly source: string;
  readonly description: string;
}

export interface Node {
  readonly id: string;
  readonly workspace_id: string;
  readonly parent_id: string | null;
  readonly name: string;
  readonly kind: NodeKind;
  readonly current_revision_id: string | null;
  readonly deleted_at: string | null;
  readonly created_at: string;
  readonly modified_at: string;
}

export type RevisionContent =
  | { readonly storage: "inline"; readonly text: string }
  | { readonly storage: "external"; readonly content_key: string };

export interface Revision {
  readonly id: string;
  readonly node_id: string;
  readonly base_revision_id: string | null;
  readonly content: RevisionContent;
  readonly content_hash: string;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly integrity_status: IntegrityStatus;
  readonly content_ownership: ContentOwnership;
  readonly status: string;
  readonly actor: string | null;
  readonly created_at: string;
}

export interface NodeEntry { readonly node: Node; readonly path: string }
export interface GrepHit { readonly node: Node; readonly path: string; readonly line_number: number; readonly line: string }
export interface NodeStat {
  readonly node: Node;
  readonly path: string;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly current_revision_id: string | null;
  readonly integrity_status: IntegrityStatus | null;
  readonly content_ownership: ContentOwnership | null;
}

export interface OpEntry {
  readonly log_id: string;
  readonly workspace_id: string;
  readonly node_id: string | null;
  readonly op: string;
  readonly actor: string | null;
  readonly idempotency_key: string | null;
  readonly from_revision_id: string | null;
  readonly to_revision_id: string | null;
  readonly detail: unknown;
  readonly created_at: string;
}

export interface Actor { readonly id: string }
export interface StagedRevision {
  readonly base_revision_id: string | null;
  readonly content: RevisionContent;
  readonly content_hash: string;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly integrity_status: IntegrityStatus;
  readonly content_ownership: ContentOwnership;
  readonly status: string;
  readonly operation: string;
}
export interface StagedOperation {
  readonly op: string;
  readonly path?: string;
  readonly source?: string;
  readonly destination?: string;
  readonly parents?: boolean;
  readonly recursive?: boolean;
  readonly revision?: StagedRevision;
}
export interface StagedOpRecord {
  readonly op_id: string;
  readonly session_id: string;
  readonly ordinal: number;
  readonly operation: StagedOperation;
  readonly content_key: string | null;
  readonly request_fingerprint: string;
  readonly created_at: string;
}
export interface StagedOpResult {
  readonly op_id: string;
  readonly ordinal: number;
  readonly node_id: string | null;
  readonly revision_id: string | null;
  readonly affected_nodes: number;
}
export interface StagedCommit {
  readonly session_id: string;
  readonly operations: readonly StagedOpResult[];
  readonly committed_at: string;
}
export interface StagingSessionInfo {
  readonly id: string;
  readonly workspace_id: string;
  readonly status: string;
  readonly actor: Actor | null;
  readonly idempotency_key: string | null;
  readonly request_fingerprint: string;
  readonly expires_at: string;
  readonly result: StagedCommit | null;
  readonly created_at: string;
  readonly finalized_at: string | null;
}
export interface UploadTicket {
  readonly upload_id: string;
  readonly url: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly expires_at: string;
}
export interface GcFailure { readonly key: string; readonly error: import("./errors.js").FsErrorFields }
export interface GcReport {
  readonly scanned_objects: number;
  readonly eligible_objects: number;
  readonly protected_objects: number;
  readonly deleted_keys: readonly string[];
  readonly would_delete_keys: readonly string[];
  readonly failures: readonly GcFailure[];
}

export type AdoptPolicy =
  | { readonly mode: "verify" }
  | { readonly mode: "declare"; readonly sha256: string; readonly sizeBytes: number };

export interface UploadOptions {
  readonly expectedSha256: string;
  readonly expectedSize: number;
  readonly mimeType: string;
  readonly ttlMs: number;
  readonly write?: WriteOptions;
}

export interface GcOptions {
  readonly gracePeriodMs: number;
  readonly batchSize: number;
  readonly dryRun?: boolean;
}

/** Serializable session watermark token (spec 0013); persistable and rebuildable across processes. */
export interface Savepoint {
  readonly workspace: string;
  readonly watermark: string;
  readonly created_at: string;
}

export type ConflictPolicy = "skip" | "abort";

export interface UndoOptions {
  readonly idempotencyKey?: string;
  readonly onConflict?: ConflictPolicy;
}

export interface RevertedOp {
  readonly source_log_id: string;
  readonly op: string;
  readonly node_id: string | null;
  readonly compensation_idempotency_key: string | null;
}

export interface UndoConflict {
  readonly source_log_id: string;
  readonly op: string;
  readonly node_id: string | null;
  readonly expected: string;
  readonly actual: string;
}

/** Exact outcome of one undoTo batch; completed is false when any conflict was hit. */
export interface UndoReport {
  readonly reverted: readonly RevertedOp[];
  readonly conflicts: readonly UndoConflict[];
  readonly completed: boolean;
}
