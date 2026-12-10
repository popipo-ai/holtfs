import {
  Bash,
  latin1FromBytes,
  unsafeBytesFromLatin1,
  type BashOptions,
  type ByteString,
  type CpOptions,
  type FileContent,
  type FsStat,
  type IFileSystem,
  type MkdirOptions,
  type RmOptions,
} from "just-bash";

import { Client } from "./client.js";
import { HoltFsError } from "./errors.js";
import type { NodeEntry, NodeStat } from "./types.js";

type JustBashEncoding = "utf8" | "utf-8" | "ascii" | "binary" | "base64" | "hex" | "latin1";
interface ReadFileOptions { readonly encoding?: JustBashEncoding | null }
interface WriteFileOptions { readonly encoding?: JustBashEncoding }
interface DirentEntry {
  readonly name: string;
  readonly isFile: boolean;
  readonly isDirectory: boolean;
  readonly isSymbolicLink: boolean;
}

/** Stable unsupported-POSIX error consumed by just-bash commands. */
export class UnsupportedFsOperationError extends Error {
  readonly code = "ENOSYS";
  readonly syscall: string;

  constructor(syscall: string) {
    super(`${syscall} is not supported by the HoltFS restricted filesystem`);
    this.name = "UnsupportedFsOperationError";
    this.syscall = syscall;
  }
}

/** Async just-bash filesystem backed by whole-file HoltFS operations. */
export class HoltFsFileSystem implements IFileSystem {
  readonly #client: Client;

  constructor(client: Client) {
    this.#client = client;
  }

  async readFile(
    path: string,
    options: ReadFileOptions | JustBashEncoding = "utf8",
  ): Promise<string> {
    const content = await this.#client.read(normalizeAbsolute(path));
    return content.data.toString(readEncoding(options));
  }

  async readFileBytes(path: string): Promise<ByteString> {
    const content = await this.#client.read(normalizeAbsolute(path));
    return unsafeBytesFromLatin1(content.data.toString("latin1"));
  }

  async readFileBuffer(path: string): Promise<Uint8Array> {
    const content = await this.#client.read(normalizeAbsolute(path));
    return Uint8Array.from(content.data);
  }

  async writeFile(
    path: string,
    content: FileContent,
    options: WriteFileOptions | JustBashEncoding = "utf8",
  ): Promise<void> {
    await this.#client.write(normalizeAbsolute(path), contentBytes(content, writeEncoding(options)));
  }

  async appendFile(
    path: string,
    content: FileContent,
    options: WriteFileOptions | JustBashEncoding = "utf8",
  ): Promise<void> {
    const normalized = normalizeAbsolute(path);
    const suffix = contentBytes(content, writeEncoding(options));
    try {
      const capabilities = await this.#client.capabilities();
      if (capabilities.revision_chain === "current_only") {
        // No revision chain exists: append is read-current + whole-file overwrite.
        // Sending a CAS base here would be rejected with `unsupported`, and the
        // absence of a current revision must not be reported as `conflict`.
        const current = await this.#client.read(normalized);
        await this.#client.write(normalized, Buffer.concat([current.data, suffix]), {
          mimeType: current.mimeType,
        });
        return;
      }
      // Capture the base before reading so a concurrent write turns the final CAS into a conflict.
      const stat = await this.#client.stat(normalized);
      const current = await this.#client.read(normalized);
      const baseRevisionId = stat.current_revision_id;
      if (baseRevisionId === null) {
        throw new HoltFsError({
          code: "conflict",
          message: "append target has no committed revision",
          hint: null,
          path: normalized,
          constraint: "base_revision",
          retryable: true,
        });
      }
      await this.#client.write(normalized, Buffer.concat([current.data, suffix]), {
        baseRevisionId,
        mimeType: current.mimeType,
      });
    } catch (error) {
      if (!isNotFound(error)) {
        throw error;
      }
      await this.#client.write(normalized, suffix);
    }
  }

  async exists(path: string): Promise<boolean> {
    try {
      await this.#client.stat(normalizeAbsolute(path));
      return true;
    } catch (error) {
      if (isNotFound(error)) {
        return false;
      }
      throw error;
    }
  }

  async stat(path: string): Promise<FsStat> {
    return mapStat(await this.#client.stat(normalizeAbsolute(path)));
  }

  async lstat(path: string): Promise<FsStat> {
    return this.stat(path);
  }

  async mkdir(path: string, options: MkdirOptions = {}): Promise<void> {
    await this.#client.mkdir(normalizeAbsolute(path), options.recursive ?? false);
  }

  async readdir(path: string): Promise<string[]> {
    const entries = await this.#client.list(normalizeAbsolute(path));
    return entries.map((entry) => entry.node.name);
  }

  async readdirWithFileTypes(path: string): Promise<DirentEntry[]> {
    const entries = await this.#client.list(normalizeAbsolute(path));
    return entries.map(mapDirent);
  }

  async rm(path: string, options: RmOptions = {}): Promise<void> {
    try {
      await this.#client.remove(normalizeAbsolute(path), options.recursive ?? false);
    } catch (error) {
      if ((options.force ?? false) && isNotFound(error)) {
        return;
      }
      throw error;
    }
  }

  async cp(source: string, destination: string, options: CpOptions = {}): Promise<void> {
    const normalizedSource = normalizeAbsolute(source);
    const normalizedDestination = normalizeAbsolute(destination);
    const sourceStat = await this.#client.stat(normalizedSource);
    if (sourceStat.node.kind === "file") {
      const content = await this.#client.read(normalizedSource);
      await this.#client.write(normalizedDestination, content.data, { mimeType: content.mimeType });
      return;
    }
    if (!(options.recursive ?? false)) {
      throw new HoltFsError({
        code: "invalid_input",
        message: "copying a directory requires recursive=true",
        hint: "pass the recursive option to copy the directory tree",
        path: normalizedSource,
        constraint: "recursive",
        retryable: false,
      });
    }
    await this.#copyDirectory(normalizedSource, normalizedDestination);
  }

  async mv(source: string, destination: string): Promise<void> {
    await this.#client.move(normalizeAbsolute(source), normalizeAbsolute(destination));
  }

  resolvePath(base: string, path: string): string {
    return normalizeAbsolute(path.startsWith("/") ? path : `${normalizeAbsolute(base)}/${path}`);
  }

  getAllPaths(): string[] {
    return [];
  }

  async chmod(_path: string, _mode: number): Promise<void> {
    throw new UnsupportedFsOperationError("chmod");
  }

  async symlink(_target: string, _linkPath: string): Promise<void> {
    throw new UnsupportedFsOperationError("symlink");
  }

  async link(_existingPath: string, _newPath: string): Promise<void> {
    throw new UnsupportedFsOperationError("link");
  }

  async readlink(_path: string): Promise<string> {
    throw new UnsupportedFsOperationError("readlink");
  }

  async realpath(path: string): Promise<string> {
    const resolved = normalizeAbsolute(path);
    await this.#client.stat(resolved);
    return resolved;
  }

  async utimes(_path: string, _atime: Date, _mtime: Date): Promise<void> {
    throw new UnsupportedFsOperationError("utimes");
  }

  async #copyDirectory(source: string, destination: string): Promise<void> {
    await this.#client.mkdir(destination, true);
    const entries = await this.#client.list(source);
    for (const entry of entries) {
      const childSource = joinAbsolute(source, entry.node.name);
      const childDestination = joinAbsolute(destination, entry.node.name);
      if (entry.node.kind === "directory") {
        await this.#copyDirectory(childSource, childDestination);
      } else {
        const content = await this.#client.read(childSource);
        await this.#client.write(childDestination, content.data, { mimeType: content.mimeType });
      }
    }
  }
}

export interface RestrictedBashOptions {
  readonly cwd?: string;
  readonly env?: Readonly<Record<string, string>>;
  readonly commands?: BashOptions["commands"];
  readonly executionLimits?: BashOptions["executionLimits"];
}

/** Build just-bash with HoltFS and without network, Python, or JavaScript execution. */
export function createRestrictedBash(client: Client, options: RestrictedBashOptions = {}): Bash {
  const bashOptions: BashOptions = {
    fs: new HoltFsFileSystem(client),
    cwd: options.cwd ?? "/",
    python: false,
    javascript: false,
  };
  if (options.env !== undefined) {
    bashOptions.env = { ...options.env };
  }
  if (options.commands !== undefined) {
    bashOptions.commands = options.commands;
  }
  if (options.executionLimits !== undefined) {
    bashOptions.executionLimits = options.executionLimits;
  }
  return new Bash(bashOptions);
}

function mapStat(stat: NodeStat): FsStat {
  const isFile = stat.node.kind === "file";
  return {
    isFile,
    isDirectory: !isFile,
    isSymbolicLink: false,
    mode: isFile ? 0o100644 : 0o040755,
    size: stat.size_bytes,
    mtime: new Date(stat.node.modified_at),
    identity: stat.node.id,
  };
}

function mapDirent(entry: NodeEntry): DirentEntry {
  return {
    name: entry.node.name,
    isFile: entry.node.kind === "file",
    isDirectory: entry.node.kind === "directory",
    isSymbolicLink: false,
  };
}

function isNotFound(error: unknown): boolean {
  return error instanceof HoltFsError && error.code === "not_found";
}

function readEncoding(options: ReadFileOptions | JustBashEncoding): BufferEncoding {
  const encoding = typeof options === "string" ? options : (options.encoding ?? "utf8");
  return nodeEncoding(encoding);
}

function writeEncoding(options: WriteFileOptions | JustBashEncoding): BufferEncoding {
  const encoding = typeof options === "string" ? options : (options.encoding ?? "utf8");
  return nodeEncoding(encoding);
}

function nodeEncoding(encoding: JustBashEncoding): BufferEncoding {
  if (encoding === "utf-8") {
    return "utf8";
  }
  if (encoding === "binary") {
    return "latin1";
  }
  return encoding;
}

function contentBytes(content: FileContent, encoding: BufferEncoding): Buffer {
  return typeof content === "string" ? Buffer.from(content, encoding) : Buffer.from(content);
}

function normalizeAbsolute(input: string): string {
  if (input.includes("\0")) {
    throw new HoltFsError({
      code: "invalid_path",
      message: "path contains a null byte",
      hint: null,
      path: input,
      constraint: "path_nul",
      retryable: false,
    });
  }
  const segments: string[] = [];
  for (const segment of input.split("/")) {
    if (segment === "" || segment === ".") {
      continue;
    }
    if (segment === "..") {
      if (segments.length === 0) {
        throw new HoltFsError({
          code: "invalid_path",
          message: "path escapes the workspace root",
          hint: null,
          path: input,
          constraint: "path_traversal",
          retryable: false,
        });
      }
      segments.pop();
      continue;
    }
    segments.push(segment);
  }
  return segments.length === 0 ? "/" : `/${segments.join("/")}`;
}

function joinAbsolute(parent: string, name: string): string {
  return parent === "/" ? `/${name}` : `${parent}/${name}`;
}

/** Convert a just-bash byte string back to owned bytes for advanced adapters. */
export function byteStringToBuffer(bytes: ByteString): Buffer {
  return Buffer.from(latin1FromBytes(bytes), "latin1");
}
