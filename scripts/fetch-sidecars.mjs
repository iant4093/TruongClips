#!/usr/bin/env node
// scripts/fetch-sidecars.mjs
// Stages pinned FFmpeg and libmpv sidecar binaries into src-tauri/resources/bin/
// with SHA-256 verification. Populated in Phase 2 (FFmpeg) & Phase 4 (libmpv).

import { mkdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const targetDir = join(root, 'src-tauri', 'resources', 'bin');

mkdirSync(targetDir, { recursive: true });
console.log(`[sidecars] Staging directory verified: ${targetDir}`);
console.log('[sidecars] No pinned binaries configured yet (Phase 1 scaffolding).');
