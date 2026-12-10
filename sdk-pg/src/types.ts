/** Domain types shared by the zero-FFI PostgreSQL client. */

export type NodeKind = "file" | "directory";
export type RevisionChain = "full" | "current_only";
export type StorageKind = "inline" | "external";
export type ContentOwnership = "managed" | "borrowed";
export type IntegrityStatus = "verified" | "declared";

/** A workspace node (mirrors the kernel `_node_json` payload). */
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

/** Content reference: inline text or an external object key. */
export type RevisionContent =
  | { readonly storage: "inline"; readonly text: string }
  | { readonly storage: "external"; readonly content_key: string };

/** A committed revision (full revision-chain profile). */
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

/** The current content snapshot on a `current_only` workspace. */
export interface ContentSnapshot {
  readonly node_id: string;
  readonly content: RevisionContent;
  readonly content_hash: string;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly integrity_status: IntegrityStatus;
  readonly content_ownership: ContentOwnership;
  readonly actor: string | null;
}

/** Two-state result of `read_current` (0019 §3.2). */
export type CurrentContent =
  | ({ readonly versioning: "versioned" } & Revision)
  | ({ readonly versioning: "unversioned" } & ContentSnapshot);

/** One directory entry with its absolute path. */
export interface NodeEntry {
  readonly node: Node;
  readonly path: string;
}

/** One `grep` hit. */
export interface GrepHit {
  readonly node: Node;
  readonly path: string;
  readonly line_number: number;
  readonly line: string;
}

/** `stat` result (mirrors `NodeStat`). */
export interface NodeStat {
  readonly node: Node;
  readonly path: string;
  readonly size_bytes: number;
  readonly mime_type: string;
  readonly current_revision_id: string | null;
  readonly integrity_status: IntegrityStatus | null;
  readonly content_ownership: ContentOwnership | null;
}

/** One operation-log entry. */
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

export interface Actor {
  readonly id: string;
}

/** Staged operation payload accepted by `op_append_staged`. */
export type StagedOperation =
  | { readonly op: "write"; readonly path: string; readonly revision: StagedRevision }
  | { readonly op: "mkdir"; readonly path: string; readonly parents: boolean }
  | { readonly op: "move"; readonly source: string; readonly destination: string }
  | { readonly op: "delete"; readonly path: string; readonly recursive: boolean }
  | { readonly op: "restore"; readonly path: string };

/** The revision payload embedded in a staged write. */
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
  readonly status: "open" | "committed" | "aborted";
  readonly actor: Actor | null;
  readonly idempotency_key: string | null;
  readonly request_fingerprint: string;
  readonly expires_at: string;
  readonly result: StagedCommit | null;
  readonly created_at: string;
  readonly finalized_at: string | null;
}

export interface UploadRequest {
  readonly id: string;
  readonly workspace_id: string;
  readonly path: string;
  readonly staging_key: string;
  readonly expected_hash: string;
  readonly expected_size: number;
  readonly mime_type: string;
  readonly base_revision_id: string | null;
  readonly status: "pending" | "committed" | "aborted";
  readonly actor: Actor | null;
  readonly idempotency_key: string | null;
  readonly request_fingerprint: string;
  readonly expires_at: string;
  readonly result: StoredUploadResult | null;
  readonly created_at: string;
  readonly finalized_at: string | null;
}

export interface UploadCommit {
  readonly upload_id: string;
  readonly node_id: string;
  readonly revision_id: string | null;
  readonly committed_at: string;
}

export interface CurrentOnlyWriteReceipt {
  readonly version: number;
  readonly node: Node;
}

/** Flat upload result; `current_only_result` appears only on `current_only`. */
export interface StoredUploadResult extends UploadCommit {
  readonly current_only_result?: CurrentOnlyWriteReceipt;
}

export interface UploadTicket {
  readonly upload_id: string;
  readonly url: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly expires_at: string;
}

export interface Savepoint {
  readonly workspace: string;
  readonly watermark: string;
  readonly created_at: string;
}

export type ConflictPolicy = "skip" | "abort";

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

export interface UndoReport {
  readonly reverted: readonly RevertedOp[];
  readonly conflicts: readonly UndoConflict[];
  readonly completed: boolean;
}

export type AdoptPolicy =
  | { readonly mode: "verify" }
  | { readonly mode: "declare"; readonly sha256: string; readonly sizeBytes: number };

/** Opaque content locator: managed keys add the configured prefix, borrowed never do. */
export type ObjectLocator =
  | { readonly kind: "managed"; readonly logicalKey: string }
  | { readonly kind: "borrowed"; readonly objectKey: string };

export interface StorageCapabilities {
  readonly get: boolean;
  readonly put: boolean;
  readonly list: boolean;
  readonly presign_get: boolean;
  readonly presign_put: boolean;
}

/** One listed object (logical managed key or borrowed raw key). */
export interface StorageObject {
  readonly key: string;
  readonly size_bytes: number;
  readonly last_modified: Date;
}

/** Kernel + storage capability declaration synthesized at open. */
export interface Capabilities {
  readonly revision_chain: RevisionChain;
  readonly presign: { readonly get: boolean; readonly put: boolean };
  readonly kernel_version: string;
  readonly kernel_contract_version: number;
  readonly layout_mode: "managed" | "bound";
  readonly layout_contract_version: number;
  readonly layout_fingerprint: string;
  readonly schema_version: number;
}
