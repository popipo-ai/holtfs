/** Storage backends and the `Managed | Borrowed` locator defense (0015 §2.4). */

import { HoltFsError, unsupported } from "./errors.js";
import type {
  ObjectLocator,
  StorageCapabilities,
  StorageObject,
} from "./types.js";
import { validateObjectKey, validateObjectLocator } from "./validate.js";

/** Thin storage contract used by external (`content/…`) file content. */
export interface StorageBackend {
  capabilities(): StorageCapabilities;
  put(locator: ObjectLocator, data: Uint8Array, contentType: string): Promise<void>;
  get(locator: ObjectLocator): Promise<Uint8Array>;
  head(locator: ObjectLocator): Promise<StorageObject>;
  copy(source: ObjectLocator, destination: ObjectLocator): Promise<void>;
  delete(locator: ObjectLocator): Promise<void>;
  list(prefix: string): Promise<readonly StorageObject[]>;
  presignGet?(locator: ObjectLocator, ttlSec: number): Promise<string>;
  presignPut?(locator: ObjectLocator, ttlSec: number, contentType: string): Promise<string>;
}

/** Options shared by the guard and the native adapters. */
export interface StoragePrefixOptions {
  /** Physical prefix prepended to managed keys only. */
  readonly managedPrefix?: string;
}

function normalizePrefix(prefix: string | undefined): string {
  if (prefix === undefined || prefix === "") {
    return "";
  }
  return prefix.endsWith("/") ? prefix.slice(0, -1) : prefix;
}

function physicalManagedKey(prefix: string, logicalKey: string): string {
  return prefix === "" ? logicalKey : `${prefix}/${logicalKey}`;
}

function storageBackendError(op: string, cause: unknown): HoltFsError {
  const notFound =
    typeof cause === "object" &&
    cause !== null &&
    (("name" in cause && (cause as { name?: unknown }).name === "NoSuchKey") ||
      ("status" in cause && (cause as { status?: unknown }).status === 404) ||
      ("$metadata" in cause &&
        typeof (cause as { $metadata?: { httpStatusCode?: unknown } }).$metadata ===
          "object" &&
        (cause as { $metadata?: { httpStatusCode?: unknown } }).$metadata?.httpStatusCode ===
          404));
  if (notFound) {
    return new HoltFsError(
      {
        code: "not_found",
        message: `${op}: object not found`,
        hint: "the object may have been deleted; re-read the node",
        path: null,
        constraint: "object",
        retryable: false,
      },
      { cause },
    );
  }
  return new HoltFsError(
    {
      code: "backend",
      message: `${op}: the object storage backend rejected the request`,
      hint: "the failure is sanitized; retry, then inspect host logs if it persists",
      path: null,
      constraint: "storage_backend",
      retryable: true,
    },
    { cause },
  );
}

function borrowedWriteRefusal(op: string): HoltFsError {
  return unsupported(
    "borrowed_content",
    `${op} is not allowed on borrowed content; HoltFS owns managed objects only`,
  );
}

/**
 * Enforce the §2.4 locator defense and apply the managed prefix.
 *
 * The wrapped backend receives **physical** keys: managed locators already
 * carry `managedPrefix`, borrowed locators are passed through untouched.
 * Borrowed objects never accept writes, deletes, copy destinations or presigned
 * PUTs; presigned PUT is limited to managed `staging/` keys.
 */
export function guardStorageBackend(
  inner: StorageBackend,
  options: StoragePrefixOptions = {},
): StorageBackend {
  const prefix = normalizePrefix(options.managedPrefix);

  const toPhysical = (locator: ObjectLocator): ObjectLocator => {
    validateObjectLocator(locator);
    if (locator.kind === "managed") {
      return { kind: "managed", logicalKey: physicalManagedKey(prefix, locator.logicalKey) };
    }
    return locator;
  };

  const toLogical = (physical: string): string => {
    if (prefix === "") {
      return physical;
    }
    const marker = `${prefix}/`;
    return physical.startsWith(marker) ? physical.slice(marker.length) : physical;
  };

  const guarded: StorageBackend = {
    capabilities: () => inner.capabilities(),
    async put(locator, data, contentType) {
      if (locator.kind === "borrowed") {
        throw borrowedWriteRefusal("put");
      }
      await inner.put(toPhysical(locator), data, contentType);
    },
    async get(locator) {
      return inner.get(toPhysical(locator));
    },
    async head(locator) {
      const object = await inner.head(toPhysical(locator));
      return { ...object, key: toLogical(object.key) };
    },
    async copy(source, destination) {
      if (destination.kind === "borrowed") {
        throw borrowedWriteRefusal("copy");
      }
      await inner.copy(toPhysical(source), toPhysical(destination));
    },
    async delete(locator) {
      if (locator.kind === "borrowed") {
        throw borrowedWriteRefusal("delete");
      }
      await inner.delete(toPhysical(locator));
    },
    async list(logicalPrefix) {
      if (logicalPrefix !== "") {
        validateObjectKey(logicalPrefix.endsWith("/") ? logicalPrefix.slice(0, -1) : logicalPrefix);
      }
      const physical = prefix === "" ? logicalPrefix : `${prefix}/${logicalPrefix}`;
      const objects = await inner.list(physical);
      return objects.map((object) => ({ ...object, key: toLogical(object.key) }));
    },
    async presignGet(locator, ttlSec) {
      if (inner.presignGet === undefined) {
        throw unsupported("presign_get", "this storage backend cannot presign GET requests");
      }
      return inner.presignGet(toPhysical(locator), ttlSec);
    },
    async presignPut(locator, ttlSec, contentType) {
      if (inner.presignPut === undefined) {
        throw unsupported("presign_put", "this storage backend cannot presign PUT requests");
      }
      if (locator.kind !== "managed" || !locator.logicalKey.startsWith("staging/")) {
        throw new HoltFsError({
          code: "invalid_input",
          message: "presigned PUT is limited to managed `staging/` keys",
          hint: "request an upload through `requestUpload`; do not presign content/ or borrowed keys",
          path: null,
          constraint: "presign_put_scope",
          retryable: false,
        });
      }
      return inner.presignPut(toPhysical(locator), ttlSec, contentType);
    },
  };

  if (inner.presignGet === undefined) {
    delete (guarded as { presignGet?: unknown }).presignGet;
  }
  if (inner.presignPut === undefined) {
    delete (guarded as { presignPut?: unknown }).presignPut;
  }
  return guarded;
}

// ---------------------------------------------------------------------------
// In-memory backend
// ---------------------------------------------------------------------------

interface MemoryObject {
  readonly data: Uint8Array;
  readonly lastModified: Date;
}

/** In-memory managed backend with optional deterministic presign URLs. */
export class MemoryStorage implements StorageBackend {
  readonly #objects = new Map<string, MemoryObject>();
  readonly #prefix: string;
  readonly #presign: boolean;

  constructor(options: { readonly managedPrefix?: string; readonly presign?: boolean } = {}) {
    this.#prefix = normalizePrefix(options.managedPrefix);
    this.#presign = options.presign ?? false;
  }

  #physical(locator: ObjectLocator): string {
    return locator.kind === "managed"
      ? physicalManagedKey(this.#prefix, locator.logicalKey)
      : locator.objectKey;
  }

  capabilities(): StorageCapabilities {
    return {
      get: true,
      put: true,
      list: true,
      presign_get: this.#presign,
      presign_put: this.#presign,
    };
  }

  async put(locator: ObjectLocator, data: Uint8Array, _contentType: string): Promise<void> {
    if (locator.kind === "borrowed") {
      throw borrowedWriteRefusal("put");
    }
    this.#objects.set(this.#physical(locator), {
      data: Uint8Array.from(data),
      lastModified: new Date(),
    });
  }

  async get(locator: ObjectLocator): Promise<Uint8Array> {
    const object = this.#objects.get(this.#physical(locator));
    if (object === undefined) {
      throw storageBackendError("get", { name: "NoSuchKey" });
    }
    return Uint8Array.from(object.data);
  }

  async head(locator: ObjectLocator): Promise<StorageObject> {
    const key = this.#physical(locator);
    const object = this.#objects.get(key);
    if (object === undefined) {
      throw storageBackendError("head", { name: "NoSuchKey" });
    }
    return {
      key: locator.kind === "managed" ? locator.logicalKey : locator.objectKey,
      size_bytes: object.data.byteLength,
      last_modified: object.lastModified,
    };
  }

  async copy(source: ObjectLocator, destination: ObjectLocator): Promise<void> {
    if (destination.kind === "borrowed") {
      throw borrowedWriteRefusal("copy");
    }
    const object = this.#objects.get(this.#physical(source));
    if (object === undefined) {
      throw storageBackendError("copy", { name: "NoSuchKey" });
    }
    this.#objects.set(this.#physical(destination), {
      data: Uint8Array.from(object.data),
      lastModified: new Date(),
    });
  }

  async delete(locator: ObjectLocator): Promise<void> {
    if (locator.kind === "borrowed") {
      throw borrowedWriteRefusal("delete");
    }
    this.#objects.delete(this.#physical(locator));
  }

  async list(prefix: string): Promise<readonly StorageObject[]> {
    const physical = this.#prefix === "" ? prefix : `${this.#prefix}/${prefix}`;
    const out: StorageObject[] = [];
    for (const [key, object] of this.#objects) {
      if (key.startsWith(physical)) {
        out.push({
          key: this.#prefix !== "" && key.startsWith(`${this.#prefix}/`)
            ? key.slice(this.#prefix.length + 1)
            : key,
          size_bytes: object.data.byteLength,
          last_modified: object.lastModified,
        });
      }
    }
    return out;
  }

  async presignGet(locator: ObjectLocator, ttlSec: number): Promise<string> {
    if (!this.#presign) {
      throw unsupported("presign_get", "this storage backend cannot presign GET requests");
    }
    const key = this.#physical(locator);
    return `memory://${key}?ttl=${ttlSec}`;
  }

  async presignPut(locator: ObjectLocator, ttlSec: number, contentType: string): Promise<string> {
    if (!this.#presign) {
      throw unsupported("presign_put", "this storage backend cannot presign PUT requests");
    }
    if (locator.kind !== "managed" || !locator.logicalKey.startsWith("staging/")) {
      throw new HoltFsError({
        code: "invalid_input",
        message: "presigned PUT is limited to managed `staging/` keys",
        hint: "request an upload through `requestUpload`",
        path: null,
        constraint: "presign_put_scope",
        retryable: false,
      });
    }
    const key = this.#physical(locator);
    return `memory://${key}?ttl=${ttlSec}&content-type=${encodeURIComponent(contentType)}`;
  }

  /** Seed a borrowed (host-owned) object without going through the write guard. */
  seedBorrowed(objectKey: string, data: Uint8Array, lastModified = new Date()): void {
    validateObjectKey(objectKey, "object_key");
    this.#objects.set(objectKey, { data: Uint8Array.from(data), lastModified });
  }

  /** Seed a managed object (logical key; the prefix is applied). */
  seedManaged(logicalKey: string, data: Uint8Array, lastModified = new Date()): void {
    validateObjectKey(logicalKey, "object_key");
    this.#objects.set(physicalManagedKey(this.#prefix, logicalKey), {
      data: Uint8Array.from(data),
      lastModified,
    });
  }

  /** Rewrite an object's `last_modified` for GC grace tests. */
  setObjectAgeForTest(key: string, lastModified: Date): void {
    const physical = key.startsWith(`${this.#prefix}/`) || this.#prefix === ""
      ? key
      : physicalManagedKey(this.#prefix, key);
    const object = this.#objects.get(physical);
    if (object === undefined) {
      throw new Error(`memory object not found: ${key}`);
    }
    this.#objects.set(physical, { data: object.data, lastModified });
  }
}

// ---------------------------------------------------------------------------
// Amazon S3 / S3-compatible
// ---------------------------------------------------------------------------

export interface S3ClientLike {
  send(command: unknown): Promise<unknown>;
}

export interface S3Commands {
  putObject(input: Record<string, unknown>): unknown;
  getObject(input: Record<string, unknown>): unknown;
  headObject(input: Record<string, unknown>): unknown;
  copyObject(input: Record<string, unknown>): unknown;
  deleteObject(input: Record<string, unknown>): unknown;
  listObjectsV2(input: Record<string, unknown>): unknown;
}

export interface S3Presign {
  get(input: Record<string, unknown>, expiresIn: number): Promise<string>;
  put(input: Record<string, unknown>, expiresIn: number): Promise<string>;
}

export interface S3StorageOptions extends StoragePrefixOptions {
  readonly bucket: string;
  readonly commands: S3Commands;
  readonly presign?: S3Presign;
}

interface S3Body {
  transformToByteArray?: () => Promise<Uint8Array>;
  [Symbol.asyncIterator]?: () => AsyncIterator<Uint8Array>;
}

async function readS3Body(body: unknown): Promise<Uint8Array> {
  if (body instanceof Uint8Array) {
    return Uint8Array.from(body);
  }
  const candidate = body as S3Body | undefined;
  if (candidate?.transformToByteArray !== undefined) {
    return candidate.transformToByteArray();
  }
  if (candidate !== undefined && typeof candidate[Symbol.asyncIterator] === "function") {
    const chunks: Uint8Array[] = [];
    for await (const chunk of candidate as AsyncIterable<Uint8Array>) {
      chunks.push(chunk);
    }
    return Buffer.concat(chunks);
  }
  throw new Error("unsupported S3 response body");
}

function s3Key(locator: ObjectLocator): string {
  return locator.kind === "managed" ? locator.logicalKey : locator.objectKey;
}

/** Wrap `@aws-sdk/client-s3` with the managed/borrowed locator defense. */
export function createS3Storage(client: S3ClientLike, options: S3StorageOptions): StorageBackend {
  const raw: StorageBackend = {
    capabilities: () => ({
      get: true,
      put: true,
      list: true,
      presign_get: options.presign !== undefined,
      presign_put: options.presign !== undefined,
    }),
    async put(locator, data, contentType) {
      try {
        await client.send(
          options.commands.putObject({
            Bucket: options.bucket,
            Key: s3Key(locator),
            Body: data,
            ContentType: contentType,
          }),
        );
      } catch (error) {
        throw storageBackendError("put", error);
      }
    },
    async get(locator) {
      try {
        const response = (await client.send(
          options.commands.getObject({ Bucket: options.bucket, Key: s3Key(locator) }),
        )) as { Body?: unknown };
        return await readS3Body(response.Body);
      } catch (error) {
        throw storageBackendError("get", error);
      }
    },
    async head(locator) {
      try {
        const response = (await client.send(
          options.commands.headObject({ Bucket: options.bucket, Key: s3Key(locator) }),
        )) as { ContentLength?: number; LastModified?: Date };
        return {
          key: s3Key(locator),
          size_bytes: response.ContentLength ?? 0,
          last_modified: response.LastModified ?? new Date(),
        };
      } catch (error) {
        throw storageBackendError("head", error);
      }
    },
    async copy(source, destination) {
      try {
        await client.send(
          options.commands.copyObject({
            Bucket: options.bucket,
            Key: s3Key(destination),
            CopySource: `${options.bucket}/${s3Key(source)}`,
          }),
        );
      } catch (error) {
        throw storageBackendError("copy", error);
      }
    },
    async delete(locator) {
      try {
        await client.send(
          options.commands.deleteObject({ Bucket: options.bucket, Key: s3Key(locator) }),
        );
      } catch (error) {
        throw storageBackendError("delete", error);
      }
    },
    async list(prefix) {
      const out: StorageObject[] = [];
      let token: string | undefined;
      do {
        const response = (await client.send(
          options.commands.listObjectsV2({
            Bucket: options.bucket,
            Prefix: prefix,
            ContinuationToken: token,
          }),
        )) as {
          Contents?: readonly { Key?: string; Size?: number; LastModified?: Date }[];
          IsTruncated?: boolean;
          NextContinuationToken?: string;
        };
        for (const entry of response.Contents ?? []) {
          if (entry.Key !== undefined) {
            out.push({
              key: entry.Key,
              size_bytes: entry.Size ?? 0,
              last_modified: entry.LastModified ?? new Date(0),
            });
          }
        }
        token = response.IsTruncated === true ? response.NextContinuationToken : undefined;
      } while (token !== undefined);
      return out;
    },
  };
  if (options.presign !== undefined) {
    const presign = options.presign;
    raw.presignGet = (locator, ttlSec) =>
      presign.get({ Bucket: options.bucket, Key: s3Key(locator) }, ttlSec);
    raw.presignPut = (locator, ttlSec, contentType) =>
      presign.put(
        { Bucket: options.bucket, Key: s3Key(locator), ContentType: contentType },
        ttlSec,
      );
  }
  return guardStorageBackend(raw, options);
}

// ---------------------------------------------------------------------------
// Alibaba Cloud OSS (ali-oss)
// ---------------------------------------------------------------------------

export interface OssClientLike {
  put(name: string, data: Uint8Array, options?: Record<string, unknown>): Promise<unknown>;
  get(name: string): Promise<{ content: Uint8Array | Buffer }>;
  head(name: string): Promise<{ res?: { headers?: Record<string, string> } }>;
  copy(name: string, source: string, options?: Record<string, unknown>): Promise<unknown>;
  delete(name: string): Promise<unknown>;
  list(query: Record<string, unknown>): Promise<{
    objects?: readonly { name: string; size: number; lastModified: string }[];
    isTruncated?: boolean;
    nextMarker?: string;
  }>;
  signatureUrl(name: string, options?: Record<string, unknown>): string;
}

export interface OssStorageOptions extends StoragePrefixOptions {}

/** Wrap an `ali-oss` client with the managed/borrowed locator defense. */
export function createOssStorage(client: OssClientLike, options: OssStorageOptions = {}): StorageBackend {
  const raw: StorageBackend = {
    capabilities: () => ({
      get: true,
      put: true,
      list: true,
      presign_get: true,
      presign_put: true,
    }),
    async put(locator, data, contentType) {
      try {
        await client.put(s3Key(locator), data, { mime: contentType });
      } catch (error) {
        throw storageBackendError("put", error);
      }
    },
    async get(locator) {
      try {
        const response = await client.get(s3Key(locator));
        return Uint8Array.from(response.content);
      } catch (error) {
        throw storageBackendError("get", error);
      }
    },
    async head(locator) {
      try {
        const response = await client.head(s3Key(locator));
        const headers = response.res?.headers ?? {};
        return {
          key: s3Key(locator),
          size_bytes: Number(headers["content-length"] ?? 0),
          last_modified: new Date(headers["last-modified"] ?? 0),
        };
      } catch (error) {
        throw storageBackendError("head", error);
      }
    },
    async copy(source, destination) {
      try {
        await client.copy(s3Key(destination), s3Key(source));
      } catch (error) {
        throw storageBackendError("copy", error);
      }
    },
    async delete(locator) {
      try {
        await client.delete(s3Key(locator));
      } catch (error) {
        throw storageBackendError("delete", error);
      }
    },
    async list(prefix) {
      const out: StorageObject[] = [];
      let marker: string | undefined;
      do {
        const response = await client.list({
          prefix,
          "max-keys": 1000,
          marker,
        });
        for (const entry of response.objects ?? []) {
          out.push({
            key: entry.name,
            size_bytes: entry.size,
            last_modified: new Date(entry.lastModified),
          });
        }
        marker = response.isTruncated === true ? response.nextMarker : undefined;
      } while (marker !== undefined);
      return out;
    },
    async presignGet(locator, ttlSec) {
      return client.signatureUrl(s3Key(locator), { expires: ttlSec });
    },
    async presignPut(locator, ttlSec, contentType) {
      return client.signatureUrl(s3Key(locator), {
        expires: ttlSec,
        method: "PUT",
        "Content-Type": contentType,
      });
    },
  };
  return guardStorageBackend(raw, options);
}

// ---------------------------------------------------------------------------
// Supabase Storage (@supabase/storage-js)
// ---------------------------------------------------------------------------

export interface SupabaseBucketLike {
  upload(
    path: string,
    data: Uint8Array,
    options?: Record<string, unknown>,
  ): Promise<{ error: unknown | null }>;
  download(path: string): Promise<{ data: Blob | null; error: unknown | null }>;
  list(
    path: string,
    options?: Record<string, unknown>,
  ): Promise<{
    data:
      | readonly {
          name: string;
          id?: string | null;
          size?: number;
          updated_at?: string;
        }[]
      | null;
    error: unknown | null;
  }>;
  copy(from: string, to: string): Promise<{ error: unknown | null }>;
  remove(paths: readonly string[]): Promise<{ error: unknown | null }>;
  createSignedUrl?(path: string, expiresIn: number): Promise<{ data: { signedUrl: string } | null }>;
  createSignedUploadUrl?(
    path: string,
  ): Promise<{ data: { signedUrl: string } | null; error: unknown | null }>;
}

export interface SupabaseStorageOptions extends StoragePrefixOptions {}

function supabaseError(op: string, error: unknown): HoltFsError {
  if (error !== null && typeof error === "object" && "statusCode" in error) {
    const status = (error as { statusCode?: unknown }).statusCode;
    if (status === "404" || status === 404) {
      return storageBackendError(op, { status: 404 });
    }
  }
  return storageBackendError(op, error);
}

function dirName(key: string): string {
  const index = key.lastIndexOf("/");
  return index < 0 ? "" : key.slice(0, index);
}

function fileName(key: string): string {
  const index = key.lastIndexOf("/");
  return index < 0 ? key : key.slice(index + 1);
}

/** Wrap a `@supabase/storage-js` bucket client with the locator defense. */
export function createSupabaseStorage(
  bucket: SupabaseBucketLike,
  options: SupabaseStorageOptions = {},
): StorageBackend {
  const raw: StorageBackend = {
    capabilities: () => ({
      get: true,
      put: true,
      list: true,
      presign_get: bucket.createSignedUrl !== undefined,
      presign_put: bucket.createSignedUploadUrl !== undefined,
    }),
    async put(locator, data, contentType) {
      const result = await bucket.upload(s3Key(locator), data, {
        contentType,
        upsert: true,
      });
      if (result.error !== null) {
        throw supabaseError("put", result.error);
      }
    },
    async get(locator) {
      const result = await bucket.download(s3Key(locator));
      if (result.error !== null || result.data === null) {
        throw supabaseError("get", result.error);
      }
      return new Uint8Array(await result.data.arrayBuffer());
    },
    async head(locator) {
      const key = s3Key(locator);
      const result = await bucket.list(dirName(key), { limit: 100, search: fileName(key) });
      if (result.error !== null || result.data === null) {
        throw supabaseError("head", result.error);
      }
      const entry = result.data.find((item) => item.name === fileName(key));
      if (entry === undefined) {
        throw storageBackendError("head", { status: 404 });
      }
      return {
        key,
        size_bytes: entry.size ?? 0,
        last_modified: entry.updated_at === undefined ? new Date(0) : new Date(entry.updated_at),
      };
    },
    async copy(source, destination) {
      const result = await bucket.copy(s3Key(source), s3Key(destination));
      if (result.error !== null) {
        throw supabaseError("copy", result.error);
      }
    },
    async delete(locator) {
      const result = await bucket.remove([s3Key(locator)]);
      if (result.error !== null) {
        throw supabaseError("delete", result.error);
      }
    },
    async list(prefix) {
      const out: StorageObject[] = [];
      const walk = async (path: string, depth: number): Promise<void> => {
        if (depth > 32) {
          throw storageBackendError("list", new Error("supabase folder depth exceeded"));
        }
        const result = await bucket.list(path, { limit: 1000 });
        if (result.error !== null || result.data === null) {
          throw supabaseError("list", result.error);
        }
        for (const entry of result.data) {
          const key = path === "" ? entry.name : `${path}${entry.name}`;
          if (entry.id === null) {
            await walk(`${key}/`, depth + 1);
          } else {
            out.push({
              key,
              size_bytes: entry.size ?? 0,
              last_modified:
                entry.updated_at === undefined ? new Date(0) : new Date(entry.updated_at),
            });
          }
        }
      };
      await walk(prefix, 0);
      return out;
    },
  };
  if (bucket.createSignedUrl !== undefined) {
    const signed = bucket.createSignedUrl.bind(bucket);
    raw.presignGet = async (locator, ttlSec) => {
      const result = await signed(s3Key(locator), ttlSec);
      if (result.data === null) {
        throw storageBackendError("presign_get", null);
      }
      return result.data.signedUrl;
    };
  }
  if (bucket.createSignedUploadUrl !== undefined) {
    const signed = bucket.createSignedUploadUrl.bind(bucket);
    raw.presignPut = async (locator) => {
      const result = await signed(s3Key(locator));
      if (result.error !== null || result.data === null) {
        throw supabaseError("presign_put", result.error);
      }
      return result.data.signedUrl;
    };
  }
  return guardStorageBackend(raw, options);
}
