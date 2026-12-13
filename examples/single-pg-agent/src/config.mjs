/** Shared constants for the single-PG reference example. */

import { fileURLToPath } from "node:url";

/** Fixed example workspace used by the demo and `.mcp.json`. */
export const WORKSPACE_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

const HOST = process.env.HOLTFS_EXAMPLE_PG_HOST ?? "127.0.0.1";
const PORT = process.env.HOLTFS_EXAMPLE_PG_PORT ?? "55433";
const DATABASE = process.env.HOLTFS_EXAMPLE_PG_DATABASE ?? "postgres";

/** Host application pool: business rows + (inherited) HoltFS kernel access. */
export const APP_DSN = `postgres://app_runtime:example-only-app@${HOST}:${PORT}/${DATABASE}`;

/** HoltFS/agent pool: kernel access only, zero privileges on schema app. */
export const HOLTFS_DSN = `postgres://holtfs_runtime:example-only-holtfs@${HOST}:${PORT}/${DATABASE}`;

/** Provisioning role used by the Makefile; never used by the demo. */
export const PROVISION_DSN = `postgres://app_owner:example-only-owner@${HOST}:${PORT}/${DATABASE}`;

/** CLI binary used by the MCP smoke test. */
export const CLI_BIN =
  process.env.HOLTFS_CLI_BIN ??
  fileURLToPath(new URL("../../../target/debug/holtfs", import.meta.url));
