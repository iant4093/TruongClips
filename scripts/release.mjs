#!/usr/bin/env node
// scripts/release.mjs
// One-command local signed Tauri release build + latest.json manifest generator.
//
// Usage: npm run app:build [-- --notes "What changed"] [-- <extra tauri build args>]
// Signing key: $TAURI_SIGNING_PRIVATE_KEY, or ~/.tauri/truongclips.key (`npx tauri signer generate`).

import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const APP_SLUG = 'truongclips';
const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const args = process.argv.slice(2);

function extractFlag(argv, longName, shortName, removeFromArgv = false) {
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === longName || (shortName && a === shortName)) {
      const val = argv[i + 1] ?? '';
      if (removeFromArgv) argv.splice(i, 2);
      return val;
    }
    if (a.startsWith(`${longName}=`)) {
      const val = a.slice(longName.length + 1);
      if (removeFromArgv) argv.splice(i, 1);
      return val;
    }
  }
  return null;
}

const notes = extractFlag(args, '--notes', null, true) ?? '';
const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
const cfgRaw = extractFlag(args, '--config', '-c', false);
let override = {};
if (cfgRaw) {
  const cfgArg = cfgRaw.trim();
  override = cfgArg.startsWith('{')
    ? JSON.parse(cfgArg)
    : existsSync(resolve(root, cfgArg))
      ? JSON.parse(readFileSync(resolve(root, cfgArg), 'utf8'))
      : {};
}
const version = override.version ?? conf.version;
const endpoint = override.plugins?.updater?.endpoints?.[0] ?? conf.plugins?.updater?.endpoints?.[0] ?? '';
const targetTriple = extractFlag(args, '--target', '-t', false);

const env = { ...process.env };
if (!env.TAURI_SIGNING_PRIVATE_KEY && !env.TAURI_SIGNING_PRIVATE_KEY_PATH) {
  const keyFile = join(homedir(), '.tauri', `${APP_SLUG}.key`);
  if (!existsSync(keyFile)) {
    console.error(`[release] No signing key. Run: npx tauri signer generate -w ~/.tauri/${APP_SLUG}.key`);
    process.exit(1);
  }
  env.TAURI_SIGNING_PRIVATE_KEY = readFileSync(keyFile, 'utf8');
}
env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ??= '';

const tauriCli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
const build = spawnSync(process.execPath, [tauriCli, 'build', ...args], { cwd: root, env, stdio: 'inherit' });
if (build.status !== 0) process.exit(build.status ?? 1);

const bundleCandidates = targetTriple
  ? [join(root, 'target', targetTriple, 'release', 'bundle'), join(root, 'src-tauri', 'target', targetTriple, 'release', 'bundle')]
  : [join(root, 'target', 'release', 'bundle'), join(root, 'src-tauri', 'target', 'release', 'bundle')];
const bundleDir = bundleCandidates.find((dir) => existsSync(dir)) ?? bundleCandidates[0];

const isMac = process.platform === 'darwin';
const platKey = isMac
  ? `darwin-${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}`
  : `windows-${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}`;
const artifactDir = join(bundleDir, isMac ? 'macos' : 'nsis');
const suffix = isMac ? '.app.tar.gz' : '-setup.exe';
const file = existsSync(artifactDir)
  ? readdirSync(artifactDir)
      .filter((f) => f.endsWith(suffix))
      .sort((a, b) => statSync(join(artifactDir, b)).mtimeMs - statSync(join(artifactDir, a)).mtimeMs)[0]
  : null;

if (file && existsSync(join(artifactDir, `${file}.sig`))) {
  const signature = readFileSync(join(artifactDir, `${file}.sig`), 'utf8').trim();
  const baseUrl = endpoint.replace(/\/latest\.json$/, '').replace(/\/latest\/download$/, `/download/v${version}`);
  const manifest = {
    version,
    notes,
    pub_date: new Date().toISOString(),
    platforms: { [platKey]: { signature, url: `${baseUrl}/${file}` } },
  };
  writeFileSync(join(bundleDir, 'latest.json'), JSON.stringify(manifest, null, 2));
  console.log(`\n[release] Wrote ${join(bundleDir, 'latest.json')} for v${version}`);
}
